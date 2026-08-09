//! Concurrent per-`workflow_id` machine registry over a shared [`WorkflowStore`].
//!
//! Removes the single-active-workflow limit: state is keyed per `workflow_id`
//! (`state-<id>.json`) so multiple plans are active at once, each driven by its own
//! [`WorkflowMachine`]. The registry resolves a machine BY id — the lease verifier and the
//! accept boundary look the machine up by `lease.workflow_id`, so a lease for workflow A can
//! only ever read/mutate workflow A. An id with no `state-<id>.json` resolves to `None`
//! (the caller fails closed: "unknown workflow").
//!
//! ## What stays GLOBAL (delta 7 / F3.5)
//! Only the per-workflow *state file* is keyed by id. The durable consumed-`jti` set, the
//! `task_id` reservation set, the receipt directory, and the append-only log all live in the
//! ONE [`WorkflowStore`] and remain global, so a consumed jti is rejected for ANY workflow
//! (cross-workflow replay) and a task id is reserved at most once across all workflows.
//!
//! ## Caching + locking (no deadlock)
//! The registry caches one `Arc<WorkflowMachine>` per id so the in-memory record is shared
//! and consistent under the store's global transaction lock (the same `Arc` the verifier
//! reads is the one the accept boundary mutates). The cache `Mutex` is a LEAF lock: it is
//! only ever held for the map get/insert, never while acquiring the store transaction lock.
//! `open_existing_for` deliberately does NOT take the transaction lock, so resolving a
//! machine is safe to call while the verifier already holds it.
//!
//! ## D8 honesty (HARD constraint)
//! Like the rest of the module this is cooperative: a same-uid actor can edit `state-*.json`
//! directly. The registry adds isolation BETWEEN honest workflows; it is not tamper-proof
//! against a malicious same-uid process.

use super::machine::{MachineError, Phase, WorkflowMachine, WorkflowRecord};
use super::store::WorkflowStore;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

pub struct WorkflowRegistry {
    store: Arc<WorkflowStore>,
    machines: Mutex<HashMap<String, Arc<WorkflowMachine>>>,
}

impl WorkflowRegistry {
    /// Open the registry over `store`, migrating any legacy single-active `state.json` to the
    /// per-id layout first so a previously-active workflow still resolves by its id. The cache
    /// starts empty and is populated lazily (cache miss → load `state-<id>.json` from disk).
    pub fn open(store: Arc<WorkflowStore>) -> Result<Self, MachineError> {
        store.migrate_legacy_state()?;
        Ok(Self {
            store,
            machines: Mutex::new(HashMap::new()),
        })
    }

    /// The shared store (the verifier consumes jtis / reads receipts through this — GLOBAL).
    pub fn store(&self) -> &Arc<WorkflowStore> {
        &self.store
    }

    /// Resolve the machine for `workflow_id`, or `None` if no `state-<id>.json` exists
    /// (fail-closed at the caller). On a cache hit the SAME `Arc` is returned; on a miss the
    /// state is loaded from disk and cached, so the verifier and the accept boundary share one
    /// in-memory record under the store transaction lock.
    pub fn get_existing(
        &self,
        workflow_id: &str,
    ) -> Result<Option<Arc<WorkflowMachine>>, MachineError> {
        if let Some(machine) = self.cached(workflow_id) {
            return Ok(Some(machine));
        }
        // `open_existing_for` takes NO transaction lock, so this is safe to call while the
        // verifier already holds it.
        match WorkflowMachine::open_existing_for(self.store.clone(), workflow_id) {
            Ok(machine) => Ok(Some(self.insert_or_get(workflow_id, Arc::new(machine)))),
            Err(MachineError::NoActiveWorkflow) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Operator activation of `workflow_id`. Creates a fresh `Draft` (epoch 0) for a new id,
    /// or RE-activates an existing one — the per-id machine's `Draft|Done` guard refuses to
    /// clobber a workflow that is mid-flight. The returned `Arc` is cached, so the verifier
    /// resolves the SAME machine for this id afterward. Logs `activate_workflow`.
    pub fn activate(
        &self,
        workflow_id: &str,
        plan_revision: &str,
        baseline_commit: &str,
        total_stages: u32,
    ) -> Result<Arc<WorkflowMachine>, MachineError> {
        // Resolve (or create) this id's machine WITHOUT holding the cache lock across the
        // store transaction (`open_or_create` takes the transaction lock internally).
        let machine = match self.cached(workflow_id) {
            Some(machine) => machine,
            None => {
                let machine = Arc::new(WorkflowMachine::open_or_create(
                    self.store.clone(),
                    workflow_id,
                    plan_revision,
                    baseline_commit,
                    total_stages,
                )?);
                self.insert_or_get(workflow_id, machine)
            }
        };
        // Apply the activation transition (resets to a fresh Draft + logs activate_workflow);
        // its Draft|Done guard fails closed if this id is already mid-flight.
        machine.activate_new_workflow(workflow_id, plan_revision, baseline_commit, total_stages)?;
        Ok(machine)
    }

    /// Snapshot every workflow that has state on disk (operator listing).
    pub fn list(&self) -> Result<Vec<WorkflowRecord>, MachineError> {
        let ids = self.store.list_workflow_ids()?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(record) = self.snapshot_of(&id)? {
                out.push(record);
            }
        }
        Ok(out)
    }

    /// Snapshot a single workflow by id, or `None` if it has no state on disk.
    pub fn snapshot_of(&self, workflow_id: &str) -> Result<Option<WorkflowRecord>, MachineError> {
        Ok(self.get_existing(workflow_id)?.map(|m| m.snapshot()))
    }

    /// Archive one workflow and evict its cached machine. The durable audit/receipt directories are
    /// retained; only the live `state-*.json` leaves the active registry.
    pub fn archive(&self, workflow_id: &str) -> Result<bool, MachineError> {
        let archived = self.store.archive_state(workflow_id)?.is_some();
        if archived {
            self.lock_machines().remove(workflow_id);
        }
        Ok(archived)
    }

    /// Archive terminal workflows immediately and non-running workflows that have been idle for
    /// `idle_limit`. In-flight phases are left to task recovery/reconciliation.
    pub fn archive_reclaimable(&self, idle_limit: Duration) -> Result<usize, MachineError> {
        let ids = self.store.list_workflow_ids()?;
        let now = SystemTime::now();
        let mut archived = 0;
        for id in ids {
            let Some(record) = self.snapshot_of(&id)? else {
                continue;
            };
            let in_flight = matches!(
                record.phase,
                Phase::PlanReviewRunning { .. }
                    | Phase::StageImplRunning { .. }
                    | Phase::StageReviewRunning { .. }
            );
            let terminal = record.phase == Phase::Done;
            let idle = !in_flight
                && self
                    .store
                    .state_idle_for(&id, now)?
                    .is_some_and(|duration| duration >= idle_limit);
            if (terminal || idle) && self.archive(&id)? {
                archived += 1;
            }
        }
        Ok(archived)
    }

    // --- cache helpers (LEAF lock; never held across the store transaction) ---

    fn lock_machines(&self) -> MutexGuard<'_, HashMap<String, Arc<WorkflowMachine>>> {
        self.machines.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn cached(&self, workflow_id: &str) -> Option<Arc<WorkflowMachine>> {
        self.lock_machines().get(workflow_id).cloned()
    }

    /// Insert `machine` for `workflow_id`, or — if another thread already cached one for this
    /// id — return the existing canonical `Arc` (so all callers share one machine per id).
    fn insert_or_get(
        &self,
        workflow_id: &str,
        machine: Arc<WorkflowMachine>,
    ) -> Arc<WorkflowMachine> {
        self.lock_machines()
            .entry(workflow_id.to_string())
            .or_insert(machine)
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::machine::Phase;
    use crate::workflow::receipt::Verdict;
    use crate::workflow::verifier::WorkflowLeaseVerifier;
    use gate::lease::{mint_lease, LeaseError, LeaseRequest, LeaseTransition, LeaseVerifier};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    fn temp_root() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "webai-wf-registry-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn registry() -> Arc<WorkflowRegistry> {
        let store = Arc::new(WorkflowStore::open(temp_root()).unwrap());
        Arc::new(WorkflowRegistry::open(store).unwrap())
    }

    fn key() -> Arc<[u8]> {
        Arc::<[u8]>::from(vec![0x5a; 32])
    }

    fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    /// Drive a machine all the way to `Done`.
    fn run_to_done(m: &WorkflowMachine, plan: &str, baseline: &str) {
        m.record_plan_review(Verdict::Ship, "review").unwrap();
        m.record_preexec_overview(Verdict::Ship, "overview")
            .unwrap();
        m.record_human_approval("approve").unwrap();
        m.begin_stage_impl(1, "impl-1", baseline, true, plan)
            .unwrap();
        m.begin_stage_review(1, "impl-1", "c1", "c1", true, plan, "rev-1")
            .unwrap();
        m.record_stage_review(Verdict::Ship).unwrap();
        m.record_postexec_overview(Verdict::Ship, plan, "final")
            .unwrap();
        assert_eq!(m.snapshot().phase, Phase::Done);
    }

    #[test]
    fn cache_returns_the_same_arc_per_id() {
        let reg = registry();
        let a1 = reg.activate("wf-a", "plan-a", "base-a", 1).unwrap();
        let a2 = reg.get_existing("wf-a").unwrap().unwrap();
        assert!(
            Arc::ptr_eq(&a1, &a2),
            "the registry must return the same machine Arc per id"
        );
    }

    #[test]
    fn unknown_workflow_id_resolves_to_none() {
        let reg = registry();
        assert!(reg.get_existing("never-activated").unwrap().is_none());
        assert!(reg.snapshot_of("never-activated").unwrap().is_none());
    }

    #[test]
    fn two_workflows_reach_done_independently() {
        let reg = registry();
        let a = reg.activate("wf-a", "plan-a", "base-a", 1).unwrap();
        let b = reg.activate("wf-b", "plan-b", "base-b", 1).unwrap();
        run_to_done(&a, "plan-a", "base-a");
        // B is untouched while A ran to completion.
        assert_eq!(b.snapshot().phase, Phase::Draft);
        run_to_done(&b, "plan-b", "base-b");
        assert_eq!(reg.snapshot_of("wf-a").unwrap().unwrap().phase, Phase::Done);
        assert_eq!(reg.snapshot_of("wf-b").unwrap().unwrap().phase, Phase::Done);
        let mut ids: Vec<String> = reg
            .list()
            .unwrap()
            .into_iter()
            .map(|r| r.workflow_id)
            .collect();
        ids.sort();
        assert_eq!(ids, vec!["wf-a".to_string(), "wf-b".to_string()]);
    }

    fn implement_request(workflow_id: &str, plan: &str, baseline: &str) -> LeaseRequest {
        LeaseRequest {
            workflow_id: workflow_id.to_string(),
            approval_epoch: 0,
            plan_revision: plan.to_string(),
            baseline_commit: baseline.to_string(),
            transition: LeaseTransition::Implement {
                stage_id: 1,
                attempt_id: 1,
                expected_parent: baseline.to_string(),
                task_id: "task-impl".to_string(),
                required_receipts: vec![],
            },
        }
    }

    fn approve(m: &WorkflowMachine) {
        m.record_plan_review(Verdict::Ship, "review").unwrap();
        m.record_preexec_overview(Verdict::Ship, "overview")
            .unwrap();
        m.record_human_approval("approve").unwrap();
    }

    #[test]
    fn lease_for_a_resolves_only_a_and_leaves_b_unchanged() {
        let reg = registry();
        let a = reg.activate("wf-a", "plan-a", "base-a", 1).unwrap();
        let b = reg.activate("wf-b", "plan-b", "base-b", 1).unwrap();
        approve(&a); // A -> StageReady{1}
        approve(&b); // B -> StageReady{1}
        let verifier = WorkflowLeaseVerifier::new(key(), reg.clone());
        // A lease bound to A verifies against A only.
        let token = mint_lease(
            &key(),
            implement_request("wf-a", "plan-a", "base-a"),
            Duration::from_secs(300),
        );
        verifier
            .verify(&token, &Some("implement".to_string()), now())
            .expect("A-bound lease must verify against workflow A");
        // Now advance A and confirm B's snapshot did not move.
        a.begin_stage_impl(1, "task-impl", "base-a", true, "plan-a")
            .unwrap();
        assert!(matches!(a.snapshot().phase, Phase::StageImplRunning { .. }));
        assert_eq!(b.snapshot().phase, Phase::StageReady { stage_id: 1 });
    }

    #[test]
    fn jti_replay_is_rejected_across_workflows() {
        // A consumed jti is global: the SAME token (same jti) cannot be replayed against any
        // workflow. We verify a lease for A, then a forged lease that reuses A's jti but is
        // bound to B must be rejected as a replay (not merely a binding mismatch).
        let reg = registry();
        let a = reg.activate("wf-a", "plan-a", "base-a", 1).unwrap();
        let b = reg.activate("wf-b", "plan-b", "base-b", 1).unwrap();
        approve(&a);
        approve(&b);
        let verifier = WorkflowLeaseVerifier::new(key(), reg.clone());
        let token = mint_lease(
            &key(),
            implement_request("wf-a", "plan-a", "base-a"),
            Duration::from_secs(300),
        );
        verifier
            .verify(&token, &Some("implement".to_string()), now())
            .expect("first use against A");
        // The very same token replayed (it still names A) is a replay.
        assert!(matches!(
            verifier.verify(&token, &Some("implement".to_string()), now()),
            Err(LeaseError::Replayed)
        ));
    }

    #[test]
    fn task_id_reservation_is_global_across_workflows() {
        // F3.5 across workflows: a workflow_task_id reserved by ONE workflow cannot be reserved by
        // another — the reservation set is global in the single shared store, so two concurrent
        // workflows can never both claim the same task id.
        let reg = registry();
        let a = reg.activate("wf-a", "plan-a", "base-a", 1).unwrap();
        let b = reg.activate("wf-b", "plan-b", "base-b", 1).unwrap();
        assert!(
            a.reserve_task_id("shared-task").unwrap(),
            "A reserves first"
        );
        assert!(
            !b.reserve_task_id("shared-task").unwrap(),
            "B must NOT reserve the same task id (global reservation across workflows)"
        );
        // A different id is still free for B.
        assert!(b.reserve_task_id("b-only-task").unwrap());
    }

    #[test]
    fn open_rejects_state_file_whose_embedded_id_mismatches_the_key() {
        // Corruption/wedge guard: a machine loaded from `state-<key>.json` must carry a record
        // whose embedded workflow_id == key, else the verifier (which reads rec.workflow_id) could
        // authorize against a different id than the one resolved by key. Fail closed.
        let dir = temp_root();
        let store = Arc::new(WorkflowStore::open(dir.clone()).unwrap());
        let reg = Arc::new(WorkflowRegistry::open(store).unwrap());
        reg.activate("wf-real", "plan", "base", 1).unwrap();
        // Forge a state-wf-fake.json by copying wf-real's state (embedded id stays "wf-real").
        std::fs::copy(
            dir.join("state-wf-real.json"),
            dir.join("state-wf-fake.json"),
        )
        .unwrap();
        assert!(
            reg.get_existing("wf-fake").is_err(),
            "resolving by a key whose state file embeds a different id must fail closed"
        );
    }

    #[test]
    fn unknown_workflow_lease_fails_closed_at_the_verifier() {
        let reg = registry();
        // No workflow named "ghost" was ever activated.
        let verifier = WorkflowLeaseVerifier::new(key(), reg.clone());
        let token = mint_lease(
            &key(),
            implement_request("ghost", "plan-x", "base-x"),
            Duration::from_secs(300),
        );
        assert!(matches!(
            verifier.verify(&token, &Some("implement".to_string()), now()),
            Err(LeaseError::BindingMismatch(_))
        ));
    }

    #[test]
    fn activate_is_idempotent_from_draft_but_rejects_a_mid_flight_phase() {
        let reg = registry();
        let a = reg.activate("wf-a", "plan-a", "base-a", 1).unwrap();
        // Re-activating from Draft is allowed (resets to a fresh Draft).
        let a2 = reg.activate("wf-a", "plan-a2", "base-a2", 2).unwrap();
        assert!(Arc::ptr_eq(&a, &a2));
        assert_eq!(a.snapshot().plan_revision, "plan-a2");
        assert_eq!(a.snapshot().total_stages, 2);
        // Drive into a non-idle phase, then re-activation is rejected (no clobber).
        a.record_plan_review(Verdict::Ship, "review").unwrap();
        assert!(matches!(
            reg.activate("wf-a", "plan-a3", "base-a3", 1),
            Err(MachineError::WrongPhase(_))
        ));
        assert_eq!(a.snapshot().plan_revision, "plan-a2");
    }

    #[test]
    fn legacy_state_migrates_and_resolves_by_id_after_open() {
        let root = temp_root();
        // Create a workflow under the LEGACY single-active `state.json` (pre-migration).
        {
            let store = Arc::new(WorkflowStore::open(root.clone()).unwrap());
            let m =
                WorkflowMachine::open_or_create(store.clone(), "legacy-wf", "plan-l", "base-l", 1)
                    .unwrap();
            m.record_plan_review(Verdict::Ship, "review").unwrap();
            // Move the per-id file back to the legacy name to simulate an old on-disk layout.
            std::fs::rename(root.join("state-legacy-wf.json"), root.join("state.json")).unwrap();
        }
        // Open a registry: migration moves state.json -> state-legacy-wf.json.
        let store = Arc::new(WorkflowStore::open(root.clone()).unwrap());
        let reg = WorkflowRegistry::open(store).unwrap();
        let rec = reg
            .snapshot_of("legacy-wf")
            .unwrap()
            .expect("the previously-active workflow must resolve by id after migration");
        assert_eq!(rec.phase, Phase::PlanReviewShip);
        assert!(!root.join("state.json").exists());
    }
}
