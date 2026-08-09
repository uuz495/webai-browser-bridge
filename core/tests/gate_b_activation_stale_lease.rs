//! Phase 0f — Gate B: activation/submit barrier race (Pro projectreview3 finding #2 + #9).
//!
//! Integration test across the `gate` (lease mint/verify) and `core::workflow` (registry +
//! machine) boundary. It proves a STALE lease for workflow A can NEVER cross-bind onto workflow B
//! after an interleaved activation:
//!
//! 1. A lease minted+verified for A resolves A's machine BY `claims.workflow_id`, even after a second workflow B is activated in the same race window (per-id isolation).
//! 2. The verify→accept→activate boundary re-checks `lease.workflow_id` binding (the D57 fix): feeding A's claims to B's machine is rejected with a BindingMismatch on `workflow_id`.
//! 3. A stale lease for a workflow that does not exist (never activated / removed) fails CLOSED.
//!
//! In every case neither workflow's state moves.
//!
//! D8: this constrains an honest same-uid caller (who could read the 0600 key); it raises the bar
//! on accidental/stale cross-workflow submission, not a malicious forger.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gate::lease::{mint_lease, LeaseError, LeaseRequest, LeaseTransition, LeaseVerifier};
use webai_dispatch_core::workflow::{
    MachineError, Phase, WorkflowLeaseVerifier, WorkflowRegistry, WorkflowStore,
};

fn key() -> Arc<[u8]> {
    Arc::<[u8]>::from(vec![0x5au8; 32])
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn temp_dir(tag: &str) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let p = std::env::temp_dir().join(format!(
        "webai-0f-gateb-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn registry(tag: &str) -> Arc<WorkflowRegistry> {
    let store = Arc::new(WorkflowStore::open(temp_dir(tag)).unwrap());
    Arc::new(WorkflowRegistry::open(store).unwrap())
}

fn plan_review_lease(wf: &str, plan: &str, base: &str, task: &str) -> String {
    mint_lease(
        &key(),
        LeaseRequest {
            workflow_id: wf.to_string(),
            approval_epoch: 0,
            plan_revision: plan.to_string(),
            baseline_commit: base.to_string(),
            transition: LeaseTransition::PlanReview {
                task_id: task.to_string(),
            },
        },
        Duration::from_secs(300),
    )
}

#[test]
fn a_lease_cannot_cross_bind_onto_b_after_an_interleaved_activation() {
    // A and B share plan_revision + baseline + approval_epoch and differ ONLY in workflow_id, so
    // the workflow_id binding is the SOLE defense isolated by this test (the other binding checks
    // would pass for A's claims on B). If the D57 workflow_id guard were removed, the cross-bind
    // below would SUCCEED — this test would then fail.
    let reg = registry("xbind");
    let machine_a = reg
        .activate("wf-a", "plan-shared", "base-shared", 1)
        .unwrap();
    let verifier = WorkflowLeaseVerifier::new(key(), reg.clone());

    // Verify an A plan-review lease — resolves A's machine by claims.workflow_id.
    let v1 = verifier
        .verify(
            &plan_review_lease("wf-a", "plan-shared", "base-shared", "pr-a1"),
            &Some("review".to_string()),
            now(),
        )
        .expect("A lease verifies against A");
    assert_eq!(v1.claims.workflow_id, "wf-a");

    // RACE WINDOW: the operator activates an independent workflow B (concurrent workflows allowed).
    let machine_b = reg
        .activate("wf-b", "plan-shared", "base-shared", 1)
        .unwrap();

    // (1) Per-id isolation: a fresh A lease STILL resolves+verifies against A (never B) post-B.
    //     jti is single-use, so use a distinct task id (distinct jti) for the second verify.
    let v2 = verifier
        .verify(
            &plan_review_lease("wf-a", "plan-shared", "base-shared", "pr-a2"),
            &Some("review".to_string()),
            now(),
        )
        .expect("A lease still verifies against A after B is activated");
    assert_eq!(v2.claims.workflow_id, "wf-a");

    // (2) D57 backstop: even if the accept boundary were (mis)pointed at B's machine, the per-machine
    //     binding re-check rejects A's claims on workflow_id — a cross-workflow mutation is impossible
    //     even though A's plan_revision/baseline/epoch all match B's.
    let cross = machine_b.begin_bound_plan_review("pr-a1", "wf-a", 0, "plan-shared", "base-shared");
    assert!(
        matches!(cross, Err(MachineError::BindingMismatch(ref s)) if s == "workflow_id"),
        "B's machine must reject an A-bound lease on workflow_id, got {cross:?}"
    );

    // (3) Neither workflow moved — both still Draft.
    assert_eq!(machine_a.snapshot().phase, Phase::Draft);
    assert_eq!(machine_b.snapshot().phase, Phase::Draft);
}

#[test]
fn a_stale_lease_for_an_unknown_workflow_fails_closed() {
    let reg = registry("ghost");
    // Only wf-real exists; a lease naming a never-activated (or removed) workflow must fail closed.
    reg.activate("wf-real", "plan-r", "base-r", 1).unwrap();
    let verifier = WorkflowLeaseVerifier::new(key(), reg.clone());

    let res = verifier.verify(
        &plan_review_lease("wf-ghost", "plan-g", "base-g", "pr-g"),
        &Some("review".to_string()),
        now(),
    );
    assert!(
        matches!(res, Err(LeaseError::BindingMismatch(ref s)) if s == "unknown workflow"),
        "a lease for an unknown workflow must fail closed, got {res:?}"
    );
}
