//! Phase 0f — Gate D: overview single-active + task-bound (Pro projectreview3 finding #3, the 0c fix).
//!
//! Integration test at the `core::workflow` machine+store boundary (the same surface the accept
//! boundary and the operator driver both use). It proves the overview gate is:
//!
//! - SINGLE-ACTIVE — once an overview run is accepted (the `pending_overview` marker is published), a second concurrent overview accept is rejected; and
//! - TASK-BOUND — the later gate verdict only advances when it names the SAME reserved overview task; a verdict for any other task is rejected.
//!
//! Both halves fail the assertions if the single-active / task-binding guard were removed.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use gate::lease::OverviewPhase;
use webai_dispatch_core::workflow::{
    MachineError, Verdict, WorkflowMachine, WorkflowRegistry, WorkflowStore,
};

fn temp_dir(tag: &str) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let p = std::env::temp_dir().join(format!(
        "webai-0f-gated-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn machine(tag: &str) -> Arc<WorkflowMachine> {
    let store = Arc::new(WorkflowStore::open(temp_dir(tag)).unwrap());
    let reg = Arc::new(WorkflowRegistry::open(store).unwrap());
    reg.activate("wf-d", "plan-d", "base-d", 1).unwrap()
}

#[test]
fn preexec_overview_is_single_active_and_verdict_is_task_bound() {
    let m = machine("preexec");
    // PlanReviewShip is the gate phase for a pre-exec overview.
    m.record_plan_review(Verdict::Ship, "review").unwrap();

    // First accept publishes the single-active marker, bound to ov-1.
    m.begin_overview(
        OverviewPhase::PreExec,
        "ov-1",
        "wf-d",
        0,
        "plan-d",
        "base-d",
    )
    .expect("first pre-exec overview accepts");
    let pending = m
        .snapshot()
        .pending_overview
        .expect("an accepted overview publishes the single-active marker");
    assert_eq!(pending.task_id, "ov-1");

    // SINGLE-ACTIVE: a second concurrent overview accept (different task) is rejected.
    let dup = m.begin_overview(
        OverviewPhase::PreExec,
        "ov-2",
        "wf-d",
        0,
        "plan-d",
        "base-d",
    );
    assert!(
        matches!(dup, Err(MachineError::BindingMismatch(_))),
        "a second concurrent overview must be rejected (single-active), got {dup:?}"
    );

    // TASK-BOUND: a verdict naming a DIFFERENT task than the reserved one is rejected.
    let wrong = m.record_preexec_overview_for_task("ov-2", Verdict::Ship, "op");
    assert!(
        matches!(wrong, Err(MachineError::BindingMismatch(_))),
        "an overview verdict must be bound to the reserved task, got {wrong:?}"
    );

    // The reserved task's verdict advances and clears the marker.
    m.record_preexec_overview_for_task("ov-1", Verdict::Ship, "op")
        .expect("the reserved overview task's verdict advances the gate");
    assert!(
        m.snapshot().pending_overview.is_none(),
        "a recorded overview verdict clears the single-active marker"
    );
}
