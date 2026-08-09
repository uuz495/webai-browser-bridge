//! Phase 0f — Gate F: result-commit cooperative-claim CONTRACT (projectreview3 finding #7 / INV-B / D8).
//!
//! This is a CONTRACT / regression-lock test, NOT an adversarial security-falsifier — and it is named
//! to say so (review fix: the prior framing over-claimed an "honesty gate" / "proof of absence of git
//! observation", which a same-boundary test cannot falsifiably establish). At the `core::workflow`
//! accept boundary the daemon has NO access to the caller's worktree, so BY DESIGN (D8) it records the
//! lease-bound `result_commit` verbatim as the observed HEAD and ASSUMES `tree_clean = true`; it does
//! NOT — and cannot at this boundary — independently observe or reject a mismatched git HEAD. This test
//! locks exactly that documented behavior: it exercises the method the accept boundary calls
//! (`begin_bound_stage_review`, api.rs:1946-1963) with a fabricated `result_commit` and asserts the
//! daemon records it verbatim and carries it into the authoritative chain. It WOULD catch a regression
//! that silently swapped in a daemon-observed value (turning the cooperative claim into something it is
//! not); it does not — and is not claimed to — prove that an adversarial rejection path exists.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use webai_dispatch_core::workflow::{
    Phase, Verdict, WorkflowMachine, WorkflowRegistry, WorkflowStore,
};

fn temp_dir(tag: &str) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let p = std::env::temp_dir().join(format!(
        "webai-0f-gatef-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn machine(tag: &str) -> Arc<WorkflowMachine> {
    let store = Arc::new(WorkflowStore::open(temp_dir(tag)).unwrap());
    let reg = Arc::new(WorkflowRegistry::open(store).unwrap());
    reg.activate("wf-f", "plan-f", "base-f", 1).unwrap()
}

fn approve(m: &WorkflowMachine) {
    m.record_plan_review(Verdict::Ship, "review").unwrap();
    m.record_preexec_overview(Verdict::Ship, "overview")
        .unwrap();
    m.record_human_approval("exit-plan-mode").unwrap();
}

#[test]
fn accept_boundary_records_the_lease_bound_result_commit_as_a_cooperative_claim() {
    let m = machine("coop");
    approve(&m);
    let baseline = m.snapshot().baseline_commit.clone(); // "base-f", the stage-1 expected parent

    // Begin stage 1 implementation at the baseline (real HEAD would be here for an honest caller).
    m.begin_stage_impl(1, "impl-f", &baseline, true, "plan-f")
        .expect("begin stage impl");

    // A result_commit that is plainly NOT an observed git HEAD — there is no worktree at all. The
    // accept boundary passes the lease's result_commit as BOTH result_commit AND observed_head with
    // tree_clean=true ASSUMED, so the bound stage review accepts it as a cooperative claim.
    let cooperative = "cooperative-claim-not-a-real-git-commit-deadbeefcafef00d";
    m.begin_bound_stage_review(
        1,
        "impl-f",
        cooperative, // result_commit
        cooperative, // observed_head (== result_commit; daemon cannot observe the worktree)
        true,        // tree_clean ASSUMED
        "plan-f",
        "review-f",
        "wf-f",
        0,
        "plan-f",
        "base-f",
    )
    .expect("the accept boundary accepts the lease-bound result_commit as a cooperative claim");

    match m.snapshot().phase {
        Phase::StageReviewRunning {
            ref result_commit,
            ref task_id,
            ..
        } => {
            assert_eq!(
                result_commit, cooperative,
                "the lease-bound result_commit is recorded verbatim (cooperative claim; the daemon has no worktree to observe)"
            );
            assert_eq!(task_id, "review-f");
        }
        other => panic!("expected StageReviewRunning, got {other:?}"),
    }

    // Contract lock: a SHIP review carries the fabricated commit into the workflow's authoritative
    // chain as the next expected parent. The daemon records the cooperative lease-bound claim; it does
    // not (and at this boundary cannot) independently verify the caller's git state (D8 / INV-B). A
    // regression that swapped in a daemon-observed value would change this and fail here.
    m.record_stage_review(Verdict::Ship)
        .expect("ship advances the single-stage workflow");
    let snap = m.snapshot();
    assert_eq!(snap.phase, Phase::ReadyForPostexec);
    assert_eq!(
        snap.expected_parent, cooperative,
        "the cooperative (fabricated) commit became the authoritative stage parent (cooperative trust)"
    );
}
