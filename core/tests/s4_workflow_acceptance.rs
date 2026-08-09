//! S4 acceptance — end-to-end integration across the workflow components (receipt
//! chain + state machine + production lease verifier + safe git + dispatch receipt).
//!
//! Maps the plan's S4 completion gate: missing/mismatched lease → rejected; unsafe
//! root → init rejected; stage chain commits without deadlock; plan change invalidates
//! approvals; two overview hard gates; atomic/durable transitions. The LIVE HTTP
//! cutover (swapping the daemon's accept-boundary verifier) is S6, which owns the live
//! daemon; this proves the enforcement logic end-to-end short of that.
//!
//! D8 honesty: every check here constrains an honest same-uid caller, not a malicious
//! one (who could read the key / edit state directly).

use gate::lease::{
    mint_lease, LeaseError, LeaseRequest, LeaseTransition, LeaseVerifier, OverviewPhase,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use webai_dispatch_core::workflow::{
    GitIdentity, MachineError, Phase, SafeRepo, Verdict, WorkflowLeaseVerifier, WorkflowMachine,
    WorkflowRegistry, WorkflowStore,
};

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn key() -> Arc<[u8]> {
    Arc::<[u8]>::from(vec![0x5a; 32])
}

fn temp_dir(tag: &str) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "webai-s4-accept-{}-{}-{}",
        tag,
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Build a fresh workflow: a real git repo (baseline committed) + a runtime store +
/// registry-cached machine OUTSIDE the worktree (delta 6), keyed to the baseline commit.
fn setup(tag: &str, total_stages: u32) -> (SafeRepo, Arc<WorkflowRegistry>, Arc<WorkflowMachine>) {
    let base = temp_dir(tag);
    let repo = SafeRepo::init(&base.join("repo"), &GitIdentity::daemon()).unwrap();
    let baseline = repo
        .commit_paths(&[], "baseline", &GitIdentity::daemon())
        .unwrap();
    // Runtime store lives outside the worktree so receipt writes never dirty the tree.
    let store = Arc::new(WorkflowStore::open(base.join("state")).unwrap());
    let registry = Arc::new(WorkflowRegistry::open(store).unwrap());
    // The registry caches the machine, so the verifier resolves the SAME Arc by id.
    let machine = registry
        .activate("wf1", "plan-r1", &baseline, total_stages)
        .unwrap();
    (repo, registry, machine)
}

fn approve(m: &WorkflowMachine) {
    m.record_plan_review(Verdict::Ship, "review").unwrap();
    m.record_preexec_overview(Verdict::Ship, "overview")
        .unwrap();
    m.record_human_approval("exit-plan-mode").unwrap();
}

fn implement_lease(rec_baseline: &str, stage_id: u32, expected_parent: &str) -> String {
    mint_lease(
        &key(),
        LeaseRequest {
            workflow_id: "wf1".to_string(),
            approval_epoch: 0,
            plan_revision: "plan-r1".to_string(),
            baseline_commit: rec_baseline.to_string(),
            transition: LeaseTransition::Implement {
                stage_id,
                attempt_id: 1,
                expected_parent: expected_parent.to_string(),
                task_id: "task-impl".to_string(),
                required_receipts: vec![],
            },
        },
        Duration::from_secs(300),
    )
}

#[test]
fn full_two_stage_workflow_commits_without_deadlock_and_reaches_done() {
    let (repo, registry, machine) = setup("happy", 2);
    let baseline = machine.snapshot().baseline_commit.clone();
    approve(&machine);
    let verifier = WorkflowLeaseVerifier::new(key(), registry.clone());

    let mut parent = baseline.clone();
    for stage in 1..=2u32 {
        // The implement lease binds the current stage + the chain's expected parent.
        assert_eq!(machine.snapshot().expected_parent, parent);
        let lease = implement_lease(&baseline, stage, &parent);
        verifier
            .verify(&lease, &Some("implement".to_string()), now())
            .unwrap_or_else(|e| panic!("stage {stage} implement lease should verify: {e}"));

        // Begin the stage at the real HEAD with a clean tree.
        let head = repo.head().unwrap();
        assert_eq!(head, parent, "HEAD must equal the expected parent");
        machine
            .begin_stage_impl(
                stage,
                &format!("impl-{stage}"),
                &head,
                repo.is_clean().unwrap(),
                "plan-r1",
            )
            .unwrap();

        // Do the work + commit it via the allowlist (never add -A).
        let file = format!("stage{stage}.txt");
        std::fs::write(repo.root().join(&file), format!("work {stage}")).unwrap();
        let result = repo
            .commit_paths(&[file], &format!("stage {stage}"), &GitIdentity::daemon())
            .unwrap();

        // Review the in-flight implementation (result == the real HEAD), then SHIP it.
        let observed = repo.head().unwrap();
        machine
            .begin_stage_review(
                stage,
                &format!("impl-{stage}"),
                &result,
                &observed,
                repo.is_clean().unwrap(),
                "plan-r1",
                &format!("rev-{stage}"),
            )
            .unwrap();
        machine.record_stage_review(Verdict::Ship).unwrap();
        parent = result;
    }

    assert_eq!(machine.snapshot().phase, Phase::ReadyForPostexec);
    machine
        .record_postexec_overview(Verdict::Ship, "plan-r1", "final")
        .unwrap();
    assert_eq!(machine.snapshot().phase, Phase::Done);
    assert!(repo.is_clean().unwrap(), "tree clean after the final stage");
    // The receipt chain log links cleanly end-to-end (delta 11).
    assert!(registry.store().read_log().unwrap().len() >= 6);
}

#[test]
fn stage_fix_first_loop_does_not_deadlock_against_real_git() {
    // F3.1 (real git): after a FIX-FIRST, the next attempt must start from the failed
    // attempt's actual commit (the real HEAD), not the stale stage baseline.
    let (repo, _registry, machine) = setup("fixloop", 1);
    let baseline = machine.snapshot().baseline_commit.clone();
    approve(&machine);

    // Attempt 1 builds on the baseline, commits C1, then review FIX-FIRST.
    assert_eq!(repo.head().unwrap(), baseline);
    machine
        .begin_stage_impl(1, "impl-1", &baseline, true, "plan-r1")
        .unwrap();
    std::fs::write(repo.root().join("a.txt"), b"v1").unwrap();
    let c1 = repo
        .commit_paths(&["a.txt".to_string()], "attempt 1", &GitIdentity::daemon())
        .unwrap();
    machine
        .begin_stage_review(
            1,
            "impl-1",
            &c1,
            &c1,
            repo.is_clean().unwrap(),
            "plan-r1",
            "rev-1",
        )
        .unwrap();
    machine.record_stage_review(Verdict::FixFirst).unwrap();

    // The real repo HEAD is now C1; the chain's attempt parent tracks it.
    assert_eq!(repo.head().unwrap(), c1);
    assert_eq!(machine.snapshot().attempt_parent, c1);
    assert_eq!(machine.snapshot().expected_parent, baseline); // authoritative parent held

    // Attempt 2 begins from the real HEAD (C1) — no deadlock — and SHIPs.
    machine
        .begin_stage_impl(1, "impl-1b", &repo.head().unwrap(), true, "plan-r1")
        .unwrap();
    std::fs::write(repo.root().join("a.txt"), b"v2").unwrap();
    let c2 = repo
        .commit_paths(&["a.txt".to_string()], "attempt 2", &GitIdentity::daemon())
        .unwrap();
    machine
        .begin_stage_review(
            1,
            "impl-1b",
            &c2,
            &c2,
            repo.is_clean().unwrap(),
            "plan-r1",
            "rev-2",
        )
        .unwrap();
    machine.record_stage_review(Verdict::Ship).unwrap();
    assert_eq!(machine.snapshot().phase, Phase::ReadyForPostexec);
    assert_eq!(machine.snapshot().expected_parent, c2);
}

#[test]
fn implement_without_approval_is_rejected_at_the_lease_boundary() {
    let (_repo, registry, machine) = setup("noapprove", 1);
    let baseline = machine.snapshot().baseline_commit.clone();
    // No approval: still in Draft, not StageReady{1}.
    let verifier = WorkflowLeaseVerifier::new(key(), registry);
    let lease = implement_lease(&baseline, 1, &baseline);
    assert!(matches!(
        verifier.verify(&lease, &Some("implement".to_string()), now()),
        Err(LeaseError::BindingMismatch(_))
    ));
}

#[test]
fn unsafe_root_init_is_rejected() {
    // A nested `git init` inside an existing repo is rejected (delta 10).
    let (repo, _registry, _machine) = setup("unsafe", 1);
    let nested = repo.root().join("nested");
    assert!(SafeRepo::init(&nested, &GitIdentity::daemon()).is_err());
}

#[test]
fn dirty_tree_and_stale_head_block_a_stage_start() {
    let (repo, _registry, machine) = setup("dirty", 1);
    approve(&machine);
    let head = repo.head().unwrap();
    // Stale HEAD → rejected.
    assert!(matches!(
        machine.begin_stage_impl(1, "impl-1", "deadbeef", true, "plan-r1"),
        Err(MachineError::UnexpectedParent { .. })
    ));
    // Dirty tree → rejected.
    assert!(matches!(
        machine.begin_stage_impl(1, "impl-1", &head, false, "plan-r1"),
        Err(MachineError::DirtyTree)
    ));
}

#[test]
fn plan_change_via_remediation_invalidates_the_old_approval_epoch() {
    let (repo, registry, machine) = setup("remediate", 1);
    let baseline = machine.snapshot().baseline_commit.clone();
    approve(&machine);

    // Run stage 1 to completion, then a material post-exec FIX-FIRST → remediation.
    let head = repo.head().unwrap();
    machine
        .begin_stage_impl(1, "impl-1", &head, true, "plan-r1")
        .unwrap();
    std::fs::write(repo.root().join("s1.txt"), b"x").unwrap();
    let result = repo
        .commit_paths(&["s1.txt".to_string()], "s1", &GitIdentity::daemon())
        .unwrap();
    let observed = repo.head().unwrap();
    machine
        .begin_stage_review(
            1,
            "impl-1",
            &result,
            &observed,
            repo.is_clean().unwrap(),
            "plan-r1",
            "rev-1",
        )
        .unwrap();
    machine.record_stage_review(Verdict::Ship).unwrap();
    machine
        .record_postexec_overview(Verdict::FixFirst, "plan-r1", "final")
        .unwrap();
    let new_epoch = machine.begin_remediation("plan-r2", &result).unwrap();
    assert_eq!(new_epoch, 1);

    // An OLD-epoch implement lease (epoch 0, old plan revision) is now rejected — the
    // approval did not carry over (delta 12).
    let verifier = WorkflowLeaseVerifier::new(key(), registry);
    let stale = implement_lease(&baseline, 1, &baseline);
    assert!(matches!(
        verifier.verify(&stale, &Some("implement".to_string()), now()),
        Err(LeaseError::BindingMismatch(_))
    ));
}

#[test]
fn both_overview_hard_gates_are_phase_bound() {
    let (_repo, registry, machine) = setup("overview", 1);
    machine.record_plan_review(Verdict::Ship, "review").unwrap();
    let verifier = WorkflowLeaseVerifier::new(key(), registry);
    let baseline = machine.snapshot().baseline_commit.clone();
    let overview = |phase: OverviewPhase| {
        mint_lease(
            &key(),
            LeaseRequest {
                workflow_id: "wf1".to_string(),
                approval_epoch: 0,
                plan_revision: "plan-r1".to_string(),
                baseline_commit: baseline.clone(),
                transition: LeaseTransition::Overview {
                    phase,
                    commit: baseline.clone(),
                    task_id: "ov-task".to_string(),
                },
            },
            Duration::from_secs(300),
        )
    };
    // Pre-exec overview valid right after plan review; post-exec is NOT (wrong gate).
    verifier
        .verify(
            &overview(OverviewPhase::PreExec),
            &Some("overview".to_string()),
            now(),
        )
        .expect("pre-exec overview matches the plan-review gate");
    assert!(matches!(
        verifier.verify(
            &overview(OverviewPhase::PostExec),
            &Some("overview".to_string()),
            now()
        ),
        Err(LeaseError::BindingMismatch(_))
    ));
}

#[test]
fn durable_lease_replay_is_rejected_across_a_daemon_restart() {
    let (_repo, registry, machine) = setup("replay", 1);
    let baseline = machine.snapshot().baseline_commit.clone();
    approve(&machine);
    let lease = implement_lease(&baseline, 1, &baseline);
    {
        let verifier = WorkflowLeaseVerifier::new(key(), registry.clone());
        verifier
            .verify(&lease, &Some("implement".to_string()), now())
            .expect("first use");
    }
    // Fresh verifier (restart) still rejects the replay — the jti is durable (delta 7).
    let verifier = WorkflowLeaseVerifier::new(key(), registry);
    assert!(matches!(
        verifier.verify(&lease, &Some("implement".to_string()), now()),
        Err(LeaseError::Replayed)
    ));
}
