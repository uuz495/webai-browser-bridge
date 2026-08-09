//! S4 workflow state machine over the durable [`WorkflowStore`].
//!
//! Realizes the design state machine + the review folds:
//! * stage base case `expected_parent = approved_baseline` for stage 1, previous
//!   passing stage `result_commit` for stage n>1 (delta 4);
//! * stage-attempt model — a FIX-FIRST review writes an evidence-only `StageAttempt`
//!   receipt and stays in the stage; only a passing review writes the authoritative
//!   `Stage` receipt and advances (delta 5);
//! * in-flight running phases so two honest launchers cannot race one stage; on result
//!   acceptance the plan-revision/epoch binding is re-checked against the persisted record,
//!   while the claimed HEAD/tree are a COOPERATIVE CLAIM under D8 (the daemon cannot observe
//!   the caller's worktree) (delta 8);
//! * remediation starts a NEW approval epoch and re-runs the gates (delta 12).
//!
//! ## D8 honesty (HARD constraint)
//! Every transition is enforced by an *honest* daemon. A same-uid actor can edit the
//! state file or receipts directly; nothing here is tamper-proof against a malicious
//! same-uid process. Receipt/state forgery is the documented option-0 limitation.

use super::receipt::{AuthorizationTuple, Receipt, ReceiptKind, Verdict, SCHEMA_VERSION};
use super::store::{StoreError, WorkflowStore};
use gate::lease::OverviewPhase;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// The persisted position of a workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum Phase {
    /// Plan drafted; awaiting a passing plan review.
    Draft,
    /// A plan-review task is in flight. New plan reviews are only started from
    /// `Draft`; the `remediation` flag is retained so older persisted in-flight
    /// records roll back to the right phase.
    PlanReviewRunning { task_id: String, remediation: bool },
    /// Plan review SHIPped; awaiting the pre-exec overview.
    PlanReviewShip,
    /// Pre-exec overview SHIPped; awaiting the persisted human approval.
    PreexecOverviewShip,
    /// Ready to begin `stage_id`. `StageReady{1}` is the post-human-approval
    /// HUMAN_APPROVED milestone.
    StageReady { stage_id: u32 },
    /// An implementation task is in flight for this stage/attempt (delta 8).
    StageImplRunning {
        stage_id: u32,
        attempt_id: u32,
        task_id: String,
    },
    /// A review task is in flight for this stage/attempt (delta 8).
    StageReviewRunning {
        stage_id: u32,
        attempt_id: u32,
        impl_task_id: String,
        result_commit: String,
        task_id: String,
    },
    /// All planned stages passed; awaiting the post-exec overview hard gate.
    ReadyForPostexec,
    /// Final overview SHIPped — workflow complete.
    Done,
    /// A material post-exec FIX-FIRST: a new approval epoch must be started (delta 12).
    RemediationDraft,
}

/// Phase 0c item 3 (FIX-FIRST): the in-flight overview marker. An overview has no persisted
/// `Phase` variant (light design — no schema bump), so the accepted/reserved overview run is
/// tracked HERE instead. It binds the gate verdict to the SAME task the accept boundary reserved
/// and enforces single-active (one pending overview at a time). Persisted as an ADDITIVE
/// `Option` field on [`WorkflowRecord`] with `#[serde(default)]`, so existing `schema_version = 1`
/// `state-<id>.json` files (which lack it) still deserialize to `None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingOverview {
    pub phase: OverviewPhase,
    pub task_id: String,
}

/// The full persisted workflow record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowRecord {
    pub schema_version: u32,
    pub workflow_id: String,
    pub approval_epoch: u64,
    pub plan_revision: String,
    pub baseline_commit: String,
    pub total_stages: u32,
    /// The AUTHORITATIVE commit the current stage is parented on (delta 4): the
    /// approved baseline before any stage passes, then the previous passing stage's
    /// result. This is what a passing stage receipt records as `parent_commit`.
    pub expected_parent: String,
    /// The commit the NEXT implementation attempt actually builds on (F3.1). Equals
    /// `expected_parent` at the start of a stage; after a FIX-FIRST it advances to the
    /// failed attempt's result commit (which IS the real git HEAD), so the next attempt
    /// can start from HEAD without a deadlock. `expected_parent` stays put so the chain
    /// stays anchored to the authoritative stage parent.
    pub attempt_parent: String,
    /// Next attempt index to use for the current stage (1-based; resets per stage).
    pub next_attempt: u32,
    pub phase: Phase,
    /// Phase 0c item 3 (FIX-FIRST): the in-flight overview run (None when no overview is in
    /// flight). ADDITIVE + `#[serde(default)]` so live `schema_version = 1` states that predate
    /// this field still load as `None` (no schema bump). See [`PendingOverview`].
    #[serde(default)]
    pub pending_overview: Option<PendingOverview>,
    /// Internal single-stage lifecycle constraint. Auto workflows do not claim that human review
    /// receipts occurred; the verifier recognizes this explicit persisted mode instead.
    #[serde(default)]
    pub auto_managed: bool,
}

impl WorkflowRecord {
    /// R2-7: reject if the worktree's observed plan revision drifted from the approved
    /// one (an approval-bound gate must not advance under a silently-changed plan).
    fn require_plan_revision(&self, observed: &str) -> Result<(), MachineError> {
        if observed == self.plan_revision {
            Ok(())
        } else {
            Err(MachineError::PlanRevisionChanged {
                observed: observed.to_string(),
                approved: self.plan_revision.clone(),
            })
        }
    }

    pub fn tuple(&self) -> AuthorizationTuple {
        AuthorizationTuple {
            workflow_id: self.workflow_id.clone(),
            plan_revision: self.plan_revision.clone(),
            baseline_commit: self.baseline_commit.clone(),
            approval_epoch: self.approval_epoch,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MachineError {
    #[error("workflow store error: {0}")]
    Store(#[from] StoreError),
    #[error("transition not allowed from the current phase: {0}")]
    WrongPhase(String),
    #[error("HEAD {head:?} does not match the expected parent {expected:?}")]
    UnexpectedParent { head: String, expected: String },
    #[error("worktree is not clean")]
    DirtyTree,
    #[error("a required receipt is missing: {0:?}")]
    MissingReceipt(String),
    #[error("stage {got} is not the workflow's current stage {expected}")]
    WrongStage { got: u32, expected: u32 },
    #[error("observed plan revision {observed:?} does not match the approved {approved:?}")]
    PlanRevisionChanged { observed: String, approved: String },
    #[error("workflow authorization binding mismatch: {0}")]
    BindingMismatch(String),
    #[error("no active workflow state to enforce")]
    NoActiveWorkflow,
    /// Phase 0c item 6: a persisted state file declares a schema version NEWER than this binary
    /// supports. Fail closed on load rather than silently mis-reading a future layout. Older/equal
    /// versions still load (live v1 states keep working). A future wire-incompatible bump writes
    /// vN states that pre-bump binaries reject with this clear message.
    #[error("state schema v{found} is newer than this binary's v{supported}; upgrade the daemon or roll the state back")]
    UnsupportedSchema { found: u32, supported: u32 },
}

/// Phase 0c item 6: reject a loaded record whose `schema_version` is GREATER than this binary's
/// `SCHEMA_VERSION`. Accepts `<= SCHEMA_VERSION` so live v1 states keep loading; only FUTURE
/// versions fail closed. Kept as a free fn so `open_or_create` and `open_existing_for` share it.
fn check_schema_version(found: u32) -> Result<(), MachineError> {
    if found > SCHEMA_VERSION {
        Err(MachineError::UnsupportedSchema {
            found,
            supported: SCHEMA_VERSION,
        })
    } else {
        Ok(())
    }
}

/// Phase 0c item 6 (FIX-FIRST): a minimal probe deserialized FIRST to read just `schema_version`
/// from the raw state bytes. `#[serde(default)]` + ignoring all other fields means it parses ANY
/// object-shaped state — including a FUTURE wire-incompatible one whose typed `WorkflowRecord`
/// shape changed — so the version gate fires with the clear `UnsupportedSchema` error BEFORE the
/// typed deserialize (which would otherwise produce a generic serde error).
#[derive(Deserialize)]
struct SchemaProbe {
    #[serde(default)]
    schema_version: u32,
}

/// Load + version-check a persisted `state-<id>.json`. Reads the raw bytes ONCE, preflights the
/// schema version (fail closed on a FUTURE version), THEN typed-deserializes the same bytes into a
/// `WorkflowRecord`. Returns `None` if the state file does not exist. Reading the bytes once (not
/// twice) means the preflight and the typed parse always see the SAME content — a concurrent write
/// between two reads can't slip a future-version state past the gate.
fn load_checked_record(
    store: &WorkflowStore,
    workflow_id: &str,
) -> Result<Option<WorkflowRecord>, MachineError> {
    let Some(bytes) = store.read_state_bytes(workflow_id)? else {
        return Ok(None);
    };
    let probe: SchemaProbe = serde_json::from_slice(&bytes).map_err(StoreError::from)?;
    check_schema_version(probe.schema_version)?;
    let record: WorkflowRecord = serde_json::from_slice(&bytes).map_err(StoreError::from)?;
    Ok(Some(record))
}

/// A workflow's live state machine. The store's coarse transaction lock is held for
/// the whole of every transition so the daemon exposes either the old-complete or
/// new-complete state (delta 7); the in-process `Mutex<WorkflowRecord>` is only ever
/// touched while that lock is held.
pub struct WorkflowMachine {
    store: Arc<WorkflowStore>,
    /// The id this machine is bound to. State persists to `state-<workflow_id>.json`, so a
    /// machine only ever reads/mutates its OWN workflow — the per-id isolation guarantee.
    workflow_id: String,
    record: Mutex<WorkflowRecord>,
}

impl WorkflowMachine {
    /// Create a brand-new workflow at `Draft`, or resume the persisted one. The
    /// identity (workflow_id/plan_revision/baseline/total_stages) is only applied when
    /// creating; on resume the persisted record wins (recovery, delta 7).
    pub fn open_or_create(
        store: Arc<WorkflowStore>,
        workflow_id: &str,
        plan_revision: &str,
        baseline_commit: &str,
        total_stages: u32,
    ) -> Result<Self, MachineError> {
        let _txn = store.lock_txn();
        // Item 6: `load_checked_record` preflights `schema_version` from raw JSON BEFORE the typed
        // deserialize, so a FUTURE wire-incompatible state fails closed with the clear
        // UnsupportedSchema message even if its typed shape changed (live v1 states still load).
        let record = match load_checked_record(&store, workflow_id)? {
            Some(existing) => {
                // Same file-key/record-id invariant as `open_existing_for`: a resumed record from
                // `state-<id>.json` must embed that id, or this machine (bound to `workflow_id`)
                // would cache a record whose embedded id differs — wedge/corruption guard (D8:
                // same-uid tampering is out of scope, this just keeps identity single-valued).
                if existing.workflow_id != workflow_id {
                    return Err(MachineError::BindingMismatch(format!(
                        "state file key {workflow_id:?} does not match embedded record workflow_id {:?}",
                        existing.workflow_id
                    )));
                }
                existing
            }
            None => {
                let fresh = WorkflowRecord {
                    schema_version: SCHEMA_VERSION,
                    workflow_id: workflow_id.to_string(),
                    approval_epoch: 0,
                    plan_revision: plan_revision.to_string(),
                    baseline_commit: baseline_commit.to_string(),
                    total_stages,
                    expected_parent: baseline_commit.to_string(),
                    attempt_parent: baseline_commit.to_string(),
                    next_attempt: 1,
                    phase: Phase::Draft,
                    pending_overview: None,
                    auto_managed: false,
                };
                store.write_state(workflow_id, &fresh)?;
                fresh
            }
        };
        drop(_txn);
        Ok(Self {
            store,
            workflow_id: workflow_id.to_string(),
            record: Mutex::new(record),
        })
    }

    /// Load an EXISTING workflow's state for `workflow_id`, erroring `NoActiveWorkflow` if
    /// none is persisted. The registry uses this at the accept boundary: it enforces an
    /// already-created workflow, never mints a fresh `Draft` (only the registry's
    /// `activate` / the workflow-aware launcher creates one). Does NOT acquire the store
    /// transaction lock: the single `state-<id>.json` read is atomic (write is rename), and
    /// the lease verifier calls this while it already holds the transaction lock.
    pub fn open_existing_for(
        store: Arc<WorkflowStore>,
        workflow_id: &str,
    ) -> Result<Self, MachineError> {
        // Item 6: raw-JSON schema preflight BEFORE the typed deserialize (see `load_checked_record`),
        // so a FUTURE state fails closed with the clear UnsupportedSchema message even if its typed
        // shape changed; live v1 states still load.
        let record =
            load_checked_record(&store, workflow_id)?.ok_or(MachineError::NoActiveWorkflow)?;
        // Identity now has two representations: the state-file key (`state-<id>.json`) and the
        // embedded `record.workflow_id`. They MUST agree, else the verifier's binding check (which
        // reads `rec.workflow_id`) would authorize against an id different from the one resolved by
        // key. Same-uid tampering is out of scope (D8); this is a corruption/wedge guard that keeps
        // the isolation argument simple — a machine loaded from `state-A.json` is always workflow A.
        if record.workflow_id != workflow_id {
            return Err(MachineError::BindingMismatch(format!(
                "state file key {workflow_id:?} does not match embedded record workflow_id {:?}",
                record.workflow_id
            )));
        }
        Ok(Self {
            store,
            workflow_id: workflow_id.to_string(),
            record: Mutex::new(record),
        })
    }

    /// Durably reserve an implement/review task id at the accept boundary (F3.5 / review
    /// R1-f1): returns `false` if the id was already reserved, so the daemon never accepts
    /// two submissions claiming the same workflow task id. Held under the store transaction
    /// lock for consistency with the surrounding verify+begin sequence.
    pub fn reserve_task_id(&self, task_id: &str) -> Result<bool, MachineError> {
        let _txn = self.store.lock_txn();
        Ok(self.store.reserve_task_id(task_id)?)
    }

    /// Snapshot the current record (for the lease verifier / status).
    pub fn snapshot(&self) -> WorkflowRecord {
        self.record
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn require_binding(
        rec: &WorkflowRecord,
        workflow_id: &str,
        approval_epoch: u64,
        plan_revision: &str,
        baseline_commit: &str,
    ) -> Result<(), MachineError> {
        if rec.workflow_id != workflow_id {
            return Err(MachineError::BindingMismatch("workflow_id".to_string()));
        }
        if rec.approval_epoch != approval_epoch {
            return Err(MachineError::BindingMismatch("approval_epoch".to_string()));
        }
        if rec.plan_revision != plan_revision {
            return Err(MachineError::BindingMismatch("plan_revision".to_string()));
        }
        if rec.baseline_commit != baseline_commit {
            return Err(MachineError::BindingMismatch("baseline_commit".to_string()));
        }
        Ok(())
    }

    // --- pre-exec gates -------------------------------------------------------

    /// Record a plan review. SHIP advances to `PlanReviewShip`; FIX-FIRST stays in
    /// `Draft` (delta 5: a failed review is evidence, not advancement).
    pub fn record_plan_review(&self, verdict: Verdict, source: &str) -> Result<(), MachineError> {
        self.record_plan_review_inner(verdict, source, None)
    }

    pub fn record_plan_review_for_task(
        &self,
        task_id: &str,
        verdict: Verdict,
        source: &str,
    ) -> Result<(), MachineError> {
        self.record_plan_review_inner(verdict, source, Some(task_id))
    }

    fn record_plan_review_inner(
        &self,
        verdict: Verdict,
        source: &str,
        required_task_id: Option<&str>,
    ) -> Result<(), MachineError> {
        let _txn = self.store.lock_txn();
        let mut rec = self.lock_record();
        let fix_first_phase = match rec.phase {
            Phase::Draft if required_task_id.is_none() => Phase::Draft,
            Phase::PlanReviewRunning {
                remediation,
                ref task_id,
            } => {
                if let Some(required) = required_task_id {
                    if task_id != required {
                        return Err(MachineError::BindingMismatch(
                            "plan_review_task_id".to_string(),
                        ));
                    }
                }
                if remediation {
                    Phase::RemediationDraft
                } else {
                    Phase::Draft
                }
            }
            ref other => return Err(MachineError::WrongPhase(format!("{other:?}"))),
        };
        let mut next = rec.clone();
        match verdict {
            Verdict::Ship => {
                let receipt =
                    self.base_receipt(&rec, ReceiptKind::PlanReview, Verdict::Ship, source);
                let stem = receipt.file_stem();
                self.store.put_receipt(&receipt)?;
                self.append_log_once(
                    &stem,
                    "plan_review_ship",
                    &rec,
                    serde_json::json!({ "source": source }),
                )?;
                next.phase = Phase::PlanReviewShip;
            }
            Verdict::FixFirst => {
                self.append_log(
                    "plan_review_fix_first",
                    &rec,
                    serde_json::json!({ "source": source }),
                )?;
                next.phase = fix_first_phase;
            }
        }
        self.commit(&mut rec, next)?;
        Ok(())
    }

    /// Begin an externally-run plan review. This is the plan-mode review task,
    /// distinct from a stage implementation review.
    pub fn begin_plan_review(&self, task_id: &str) -> Result<(), MachineError> {
        self.begin_plan_review_inner(task_id, None)
    }

    pub fn begin_bound_plan_review(
        &self,
        task_id: &str,
        workflow_id: &str,
        approval_epoch: u64,
        plan_revision: &str,
        baseline_commit: &str,
    ) -> Result<(), MachineError> {
        self.begin_plan_review_inner(
            task_id,
            Some((workflow_id, approval_epoch, plan_revision, baseline_commit)),
        )
    }

    fn begin_plan_review_inner(
        &self,
        task_id: &str,
        binding: Option<(&str, u64, &str, &str)>,
    ) -> Result<(), MachineError> {
        let _txn = self.store.lock_txn();
        let mut rec = self.lock_record();
        if let Some((workflow_id, approval_epoch, plan_revision, baseline_commit)) = binding {
            Self::require_binding(
                &rec,
                workflow_id,
                approval_epoch,
                plan_revision,
                baseline_commit,
            )?;
        }
        let remediation = match rec.phase {
            Phase::Draft => false,
            ref other => return Err(MachineError::WrongPhase(format!("{other:?}"))),
        };
        self.append_log(
            "begin_plan_review",
            &rec,
            serde_json::json!({ "task_id": task_id, "remediation": remediation }),
        )?;
        let mut next = rec.clone();
        next.phase = Phase::PlanReviewRunning {
            task_id: task_id.to_string(),
            remediation,
        };
        self.commit(&mut rec, next)?;
        Ok(())
    }

    /// Begin an overview run (Phase 0c item 3, FIX-FIRST). Sets the in-flight `pending_overview`
    /// marker to the accepted/reserved overview task WITHOUT changing the `Phase` (light design —
    /// no new persisted Phase variant). The gate phase must match the overview kind (pre-exec at
    /// `PlanReviewShip`, post-exec at `ReadyForPostexec`), and only ONE overview may be in flight
    /// (single-active): a second `begin_overview` while one is pending is rejected. The daemon
    /// accept boundary durably reserves the task id BEFORE calling this (binding tuple checked like
    /// the other `begin_bound_*` methods), so the marker is published only after reservation
    /// succeeds (round-2 race fix). D8: cooperative governance + audit, not tamper-proof.
    pub fn begin_overview(
        &self,
        phase: OverviewPhase,
        task_id: &str,
        workflow_id: &str,
        approval_epoch: u64,
        plan_revision: &str,
        baseline_commit: &str,
    ) -> Result<(), MachineError> {
        let _txn = self.store.lock_txn();
        let mut rec = self.lock_record();
        Self::require_binding(
            &rec,
            workflow_id,
            approval_epoch,
            plan_revision,
            baseline_commit,
        )?;
        // The overview kind must match the gate the workflow is waiting on.
        let phase_ok = matches!(
            (phase, &rec.phase),
            (OverviewPhase::PreExec, Phase::PlanReviewShip)
                | (OverviewPhase::PostExec, Phase::ReadyForPostexec)
        );
        if !phase_ok {
            return Err(MachineError::WrongPhase(format!("{:?}", rec.phase)));
        }
        // Single-active: refuse a second overview while one is already pending.
        if rec.pending_overview.is_some() {
            return Err(MachineError::BindingMismatch(
                "an overview is already in flight for this workflow".to_string(),
            ));
        }
        self.append_log(
            "begin_overview",
            &rec,
            serde_json::json!({ "phase": format!("{phase:?}"), "task_id": task_id }),
        )?;
        let mut next = rec.clone();
        next.pending_overview = Some(PendingOverview {
            phase,
            task_id: task_id.to_string(),
        });
        self.commit(&mut rec, next)?;
        Ok(())
    }

    /// R2-3 sibling for overview: roll back an unspawned overview accept (the daemon set
    /// `pending_overview` then failed to reserve/create the task), clearing the marker only when it
    /// still names the given task. Keeps a synchronous accept→create failure from wedging the
    /// workflow with a stale `pending_overview` that blocks every future overview (single-active).
    pub fn rollback_unspawned_overview(
        &self,
        task_id: &str,
        reason: &str,
    ) -> Result<(), MachineError> {
        let _txn = self.store.lock_txn();
        let mut rec = self.lock_record();
        match &rec.pending_overview {
            Some(p) if p.task_id == task_id => {}
            other => return Err(MachineError::WrongPhase(format!("{other:?}"))),
        }
        self.append_log(
            "rollback_unspawned_overview",
            &rec,
            serde_json::json!({ "task_id": task_id, "reason": reason }),
        )?;
        let mut next = rec.clone();
        next.pending_overview = None;
        self.commit(&mut rec, next)?;
        Ok(())
    }

    /// Record the pre-exec overview. SHIP advances to `PreexecOverviewShip`; FIX-FIRST
    /// returns to `Draft` (invalidating downstream gates).
    pub fn record_preexec_overview(
        &self,
        verdict: Verdict,
        source: &str,
    ) -> Result<(), MachineError> {
        self.record_preexec_overview_inner(verdict, source, None)
    }

    /// Phase 0c item 3 (FIX-FIRST): the operator path. Binds the verdict to the SAME overview task
    /// the accept boundary reserved (`pending_overview == Some({PreExec, task_id})`) and clears the
    /// marker, so an operator cannot advance the gate with an unrelated Done task.
    pub fn record_preexec_overview_for_task(
        &self,
        task_id: &str,
        verdict: Verdict,
        source: &str,
    ) -> Result<(), MachineError> {
        self.record_preexec_overview_inner(verdict, source, Some(task_id))
    }

    fn record_preexec_overview_inner(
        &self,
        verdict: Verdict,
        source: &str,
        required_task_id: Option<&str>,
    ) -> Result<(), MachineError> {
        let _txn = self.store.lock_txn();
        let mut rec = self.lock_record();
        if rec.phase != Phase::PlanReviewShip {
            return Err(MachineError::WrongPhase(format!("{:?}", rec.phase)));
        }
        // Operator path: the verdict must name the pending (accepted/reserved) overview task.
        if let Some(required) = required_task_id {
            match &rec.pending_overview {
                Some(p) if p.phase == OverviewPhase::PreExec && p.task_id == required => {}
                _ => {
                    return Err(MachineError::BindingMismatch(
                        "preexec_overview_task_id".to_string(),
                    ))
                }
            }
        }
        let mut next = rec.clone();
        // The overview run is done (either verdict), so clear the in-flight marker on the bound path.
        if required_task_id.is_some() {
            next.pending_overview = None;
        }
        match verdict {
            Verdict::Ship => {
                let receipt =
                    self.base_receipt(&rec, ReceiptKind::PreexecOverview, Verdict::Ship, source);
                let stem = receipt.file_stem();
                self.store.put_receipt(&receipt)?;
                self.append_log_once(
                    &stem,
                    "preexec_overview_ship",
                    &rec,
                    serde_json::json!({ "source": source }),
                )?;
                next.phase = Phase::PreexecOverviewShip;
            }
            Verdict::FixFirst => {
                self.append_log(
                    "preexec_overview_fix_first",
                    &rec,
                    serde_json::json!({ "source": source }),
                )?;
                next.phase = Phase::Draft;
            }
        }
        self.commit(&mut rec, next)?;
        Ok(())
    }

    /// Persist the human approval (delta 3: keyed by workflow_id + baseline_commit +
    /// approval_epoch). Advances `PreexecOverviewShip -> StageReady{1}`.
    pub fn record_human_approval(&self, source: &str) -> Result<(), MachineError> {
        let _txn = self.store.lock_txn();
        let mut rec = self.lock_record();
        if rec.phase != Phase::PreexecOverviewShip {
            return Err(MachineError::WrongPhase(format!("{:?}", rec.phase)));
        }
        let receipt = self.base_receipt(&rec, ReceiptKind::HumanApproval, Verdict::Ship, source);
        let stem = receipt.file_stem();
        // R2-1: receipt is create-once idempotent (F1.1); the log is idempotent by stem,
        // so a crash-resumed transition logs exactly once and never advances with the
        // accepted transition missing from the audit log.
        self.store.put_receipt(&receipt)?;
        self.append_log_once(
            &stem,
            "human_approval",
            &rec,
            serde_json::json!({ "source": source }),
        )?;
        let mut next = rec.clone();
        next.phase = Phase::StageReady { stage_id: 1 };
        self.commit(&mut rec, next)?;
        Ok(())
    }

    // --- stage chain ----------------------------------------------------------

    /// Begin a stage implementation (delta 4 + delta 8). Requires the workflow to be
    /// `StageReady{stage_id}`, `head == attempt_parent` (F3.1 — the real git HEAD, which
    /// after a FIX-FIRST is the failed attempt's commit), and a clean tree.
    pub fn begin_stage_impl(
        &self,
        stage_id: u32,
        impl_task_id: &str,
        head: &str,
        tree_clean: bool,
        observed_plan_revision: &str,
    ) -> Result<u32, MachineError> {
        self.begin_stage_impl_inner(
            stage_id,
            impl_task_id,
            head,
            tree_clean,
            observed_plan_revision,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn begin_bound_stage_impl(
        &self,
        stage_id: u32,
        impl_task_id: &str,
        head: &str,
        tree_clean: bool,
        observed_plan_revision: &str,
        workflow_id: &str,
        approval_epoch: u64,
        plan_revision: &str,
        baseline_commit: &str,
    ) -> Result<u32, MachineError> {
        self.begin_stage_impl_inner(
            stage_id,
            impl_task_id,
            head,
            tree_clean,
            observed_plan_revision,
            Some((workflow_id, approval_epoch, plan_revision, baseline_commit)),
        )
    }

    fn begin_stage_impl_inner(
        &self,
        stage_id: u32,
        impl_task_id: &str,
        head: &str,
        tree_clean: bool,
        observed_plan_revision: &str,
        binding: Option<(&str, u64, &str, &str)>,
    ) -> Result<u32, MachineError> {
        let _txn = self.store.lock_txn();
        let mut rec = self.lock_record();
        if let Some((workflow_id, approval_epoch, plan_revision, baseline_commit)) = binding {
            Self::require_binding(
                &rec,
                workflow_id,
                approval_epoch,
                plan_revision,
                baseline_commit,
            )?;
        }
        match rec.phase {
            Phase::StageReady { stage_id: ready } if ready == stage_id => {}
            Phase::StageReady { stage_id: ready } => {
                return Err(MachineError::WrongStage {
                    got: stage_id,
                    expected: ready,
                })
            }
            ref other => return Err(MachineError::WrongPhase(format!("{other:?}"))),
        }
        // R2-7: stage start is approval-bound — the worktree's plan must still match.
        rec.require_plan_revision(observed_plan_revision)?;
        if head != rec.attempt_parent {
            return Err(MachineError::UnexpectedParent {
                head: head.to_string(),
                expected: rec.attempt_parent.clone(),
            });
        }
        if !tree_clean {
            return Err(MachineError::DirtyTree);
        }
        let attempt_id = rec.next_attempt;
        // Item 2: tag the origin so the operator-driver path (advance_workflow BeginStageImpl,
        // binding == None) is distinguishable in the audit log from the accept-boundary path
        // (a verified+bound lease, binding == Some).
        let source = if binding.is_some() {
            "accept-boundary"
        } else {
            "operator-driver"
        };
        self.append_log(
            "begin_stage_impl",
            &rec,
            serde_json::json!({ "stage_id": stage_id, "attempt_id": attempt_id, "task_id": impl_task_id, "source": source }),
        )?;
        let mut next = rec.clone();
        next.phase = Phase::StageImplRunning {
            stage_id,
            attempt_id,
            task_id: impl_task_id.to_string(),
        };
        self.commit(&mut rec, next)?;
        Ok(attempt_id)
    }

    /// Begin the review of a completed implementation (delta 8 + F3.4).
    ///
    /// D8 honesty: `observed_head` / `tree_clean` are a COOPERATIVE CLAIM, not daemon-observed —
    /// the daemon cannot see the caller's worktree. On the bound accept-boundary path the
    /// lease-bound `result_commit` is reflected as `observed_head` (and `tree_clean = true` is
    /// assumed), raised by the lease HMAC + audited; on the operator-driver path the driver supplies
    /// its own claimed values. The inner check that `result_commit == observed_head` and the tree is
    /// clean only CROSS-CHECKS the supplied claim (rejecting an internally inconsistent one); it is
    /// NOT independent verification of the caller's real git state. Gated to the same in-flight
    /// stage/attempt/task.
    #[allow(clippy::too_many_arguments)]
    pub fn begin_stage_review(
        &self,
        stage_id: u32,
        impl_task_id: &str,
        result_commit: &str,
        observed_head: &str,
        tree_clean: bool,
        observed_plan_revision: &str,
        review_task_id: &str,
    ) -> Result<(), MachineError> {
        self.begin_stage_review_inner(
            stage_id,
            impl_task_id,
            result_commit,
            observed_head,
            tree_clean,
            observed_plan_revision,
            review_task_id,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn begin_bound_stage_review(
        &self,
        stage_id: u32,
        impl_task_id: &str,
        result_commit: &str,
        observed_head: &str,
        tree_clean: bool,
        observed_plan_revision: &str,
        review_task_id: &str,
        workflow_id: &str,
        approval_epoch: u64,
        plan_revision: &str,
        baseline_commit: &str,
    ) -> Result<(), MachineError> {
        self.begin_stage_review_inner(
            stage_id,
            impl_task_id,
            result_commit,
            observed_head,
            tree_clean,
            observed_plan_revision,
            review_task_id,
            Some((workflow_id, approval_epoch, plan_revision, baseline_commit)),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_stage_review_inner(
        &self,
        stage_id: u32,
        impl_task_id: &str,
        result_commit: &str,
        observed_head: &str,
        tree_clean: bool,
        observed_plan_revision: &str,
        review_task_id: &str,
        binding: Option<(&str, u64, &str, &str)>,
    ) -> Result<(), MachineError> {
        let _txn = self.store.lock_txn();
        let mut rec = self.lock_record();
        if let Some((workflow_id, approval_epoch, plan_revision, baseline_commit)) = binding {
            Self::require_binding(
                &rec,
                workflow_id,
                approval_epoch,
                plan_revision,
                baseline_commit,
            )?;
        }
        let attempt_id = match &rec.phase {
            Phase::StageImplRunning {
                stage_id: s,
                attempt_id,
                task_id,
            } if *s == stage_id && task_id == impl_task_id => *attempt_id,
            other => return Err(MachineError::WrongPhase(format!("{other:?}"))),
        };
        // R2-7: result acceptance is approval-bound (HEAD/tree/PLAN, not just HEAD/tree)
        // — reject if the implementation changed the plan file out from under the approval.
        rec.require_plan_revision(observed_plan_revision)?;
        // F3.4 (D8 cooperative claim): cross-check the SUPPLIED claim — the claimed `result_commit`
        // must equal the SUPPLIED `observed_head` and the SUPPLIED tree must be clean. This rejects
        // an internally inconsistent claim; it is NOT independent verification of the caller's
        // worktree (the daemon cannot observe it). On the accept-boundary path both values are the
        // same lease-bound result_commit, so this check is satisfied by construction.
        if result_commit != observed_head {
            return Err(MachineError::UnexpectedParent {
                head: observed_head.to_string(),
                expected: result_commit.to_string(),
            });
        }
        if !tree_clean {
            return Err(MachineError::DirtyTree);
        }
        // Item 2: tag the origin (operator-driver vs accept-boundary) in the audit log.
        let source = if binding.is_some() {
            "accept-boundary"
        } else {
            "operator-driver"
        };
        self.append_log(
            "begin_stage_review",
            &rec,
            serde_json::json!({
                "stage_id": stage_id,
                "attempt_id": attempt_id,
                "impl_task_id": impl_task_id,
                "result_commit": result_commit,
                "review_task_id": review_task_id,
                "source": source,
            }),
        )?;
        let mut next = rec.clone();
        next.phase = Phase::StageReviewRunning {
            stage_id,
            attempt_id,
            impl_task_id: impl_task_id.to_string(),
            result_commit: result_commit.to_string(),
            task_id: review_task_id.to_string(),
        };
        self.commit(&mut rec, next)?;
        Ok(())
    }

    /// Abandon an in-flight implementation or review whose task died or was rejected
    /// (F3.3 — recovery from a crashed/stuck running phase). Discards the in-flight
    /// attempt's untrusted work: returns to `StageReady{stage_id}`, bumps the attempt
    /// counter, and resets `attempt_parent` to the authoritative stage parent, so the
    /// next attempt restarts cleanly from the stage's start (the operator/daemon resets
    /// the worktree HEAD to `expected_parent` before re-beginning). Valid only from a
    /// running phase.
    pub fn abandon_in_flight(&self, reason: &str) -> Result<(), MachineError> {
        let _txn = self.store.lock_txn();
        let mut rec = self.lock_record();
        let (stage_id, attempt_id, kind) = match &rec.phase {
            Phase::PlanReviewRunning { remediation, .. } => (
                0,
                0,
                if *remediation {
                    "plan_review_remediation"
                } else {
                    "plan_review"
                },
            ),
            Phase::StageImplRunning {
                stage_id,
                attempt_id,
                ..
            } => (*stage_id, *attempt_id, "impl"),
            Phase::StageReviewRunning {
                stage_id,
                attempt_id,
                ..
            } => (*stage_id, *attempt_id, "review"),
            other => return Err(MachineError::WrongPhase(format!("{other:?}"))),
        };
        self.append_log(
            "abandon_in_flight",
            &rec,
            serde_json::json!({
                "stage_id": stage_id,
                "attempt_id": attempt_id,
                "kind": kind,
                "reason": reason,
            }),
        )?;
        let mut next = rec.clone();
        if let Phase::PlanReviewRunning { remediation, .. } = rec.phase {
            next.phase = if remediation {
                Phase::RemediationDraft
            } else {
                Phase::Draft
            };
        } else {
            next.attempt_parent = next.expected_parent.clone();
            next.next_attempt = attempt_id + 1;
            next.phase = Phase::StageReady { stage_id };
        }
        self.commit(&mut rec, next)?;
        Ok(())
    }

    /// Like [`abandon_in_flight`], but abandons ONLY if the CURRENT in-flight phase still names
    /// `expected_task_id`. Closes the auto-reconcile stale-snapshot race (Phase 1B review finding): a
    /// reconcile pass that snapshotted the workflow in a running phase for task T1 must NOT abandon a
    /// NEWER in-flight task T2 that the workflow legitimately entered between the snapshot and this
    /// call. The task-id check runs under the SAME store txn lock as the abandon, so it is atomic (no
    /// check-then-act gap). Returns `Ok(true)` if abandoned, `Ok(false)` if the current phase no
    /// longer names `expected_task_id` (a safe no-op — the snapshot was stale).
    pub fn abandon_in_flight_if_task(
        &self,
        expected_task_id: &str,
        reason: &str,
    ) -> Result<bool, MachineError> {
        let _txn = self.store.lock_txn();
        let mut rec = self.lock_record();
        let (stage_id, attempt_id, kind) = match &rec.phase {
            Phase::PlanReviewRunning {
                task_id,
                remediation,
            } if task_id == expected_task_id => (
                0,
                0,
                if *remediation {
                    "plan_review_remediation"
                } else {
                    "plan_review"
                },
            ),
            Phase::StageImplRunning {
                stage_id,
                attempt_id,
                task_id,
            } if task_id == expected_task_id => (*stage_id, *attempt_id, "impl"),
            Phase::StageReviewRunning {
                stage_id,
                attempt_id,
                task_id,
                ..
            } if task_id == expected_task_id => (*stage_id, *attempt_id, "review"),
            // Current phase is not a running phase naming expected_task_id — the snapshot is stale
            // (the workflow advanced and/or entered a new in-flight task). Safe no-op.
            _ => return Ok(false),
        };
        self.append_log(
            "abandon_in_flight",
            &rec,
            serde_json::json!({
                "stage_id": stage_id,
                "attempt_id": attempt_id,
                "kind": kind,
                "reason": reason,
                "task_id": expected_task_id,
            }),
        )?;
        let mut next = rec.clone();
        if let Phase::PlanReviewRunning { remediation, .. } = rec.phase {
            next.phase = if remediation {
                Phase::RemediationDraft
            } else {
                Phase::Draft
            };
        } else {
            next.attempt_parent = next.expected_parent.clone();
            next.next_attempt = attempt_id + 1;
            next.phase = Phase::StageReady { stage_id };
        }
        self.commit(&mut rec, next)?;
        Ok(true)
    }

    /// Phase 0c item 5: operator escape from a STUCK non-terminal phase. `abandon_in_flight` only
    /// recovers the in-flight running phases (PlanReviewRunning/StageImplRunning/StageReviewRunning);
    /// this resets ANY non-`Done` phase — including the IDLE non-terminal ones (PlanReviewShip,
    /// PreexecOverviewShip, StageReady, ReadyForPostexec, RemediationDraft) that `abandon_in_flight`
    /// refuses — back to a fresh `Draft`, with a `reason` audited. The chain pointers are reset to
    /// the approved baseline (a clean Draft re-runs the gates from the start) and any in-flight
    /// overview marker is cleared.
    ///
    /// BLOCKING-2 (FIX-FIRST): the approval epoch is BUMPED (`approval_epoch += 1`). A force-reset
    /// re-enters phases the workflow already passed, so an UNCONSUMED lease minted before the reset
    /// (bound to the old epoch) would otherwise re-validate once that phase is reached again. Bumping
    /// the epoch invalidates every outstanding pre-reset lease at the verifier's `approval_epoch`
    /// binding check — the same epoch-invalidation `begin_remediation` relies on. `Done` is excluded
    /// — use `activate` to start fresh from a completed workflow. Audit names the workflow_id (added
    /// by `append_log`), the from-phase, the new epoch, and the reason.
    ///
    /// D8 honesty: cooperative governance + audit, not tamper-proof against a malicious same-uid
    /// actor who could edit the state file directly.
    pub fn force_reset_to_draft(&self, reason: &str) -> Result<(), MachineError> {
        let _txn = self.store.lock_txn();
        let mut rec = self.lock_record();
        if rec.phase == Phase::Done {
            // A completed workflow is not force-resettable this way; activate to start fresh.
            return Err(MachineError::WrongPhase(format!("{:?}", rec.phase)));
        }
        let from_phase = format!("{:?}", rec.phase);
        let mut next = rec.clone();
        // BLOCKING-2: a new epoch invalidates all outstanding pre-reset leases (old-epoch bound).
        next.approval_epoch += 1;
        // A clean Draft: re-anchor the chain pointers to the approved baseline and reset the
        // attempt counter so the re-run begins from the stage's start (mirrors a fresh Draft).
        next.expected_parent = next.baseline_commit.clone();
        next.attempt_parent = next.baseline_commit.clone();
        next.next_attempt = 1;
        next.phase = Phase::Draft;
        // Drop any in-flight overview marker — the reset abandons it.
        next.pending_overview = None;
        // Log against `next` so the audit names the post-reset (new) epoch.
        self.append_log(
            "force_reset_to_draft",
            &next,
            serde_json::json!({
                "from_phase": from_phase,
                "approval_epoch": next.approval_epoch,
                "reason": reason,
            }),
        )?;
        self.commit(&mut rec, next)?;
        Ok(())
    }

    /// Finish an internally managed, implementation-only workflow when its bound
    /// task reaches a terminal state. Auto workflows deliberately skip the legacy
    /// review/overview phases; those intents no longer participate in workflow
    /// enforcement. Returns false when this machine is not waiting on `task_id`.
    pub fn complete_auto_implement(
        &self,
        task_id: &str,
        succeeded: bool,
    ) -> Result<bool, MachineError> {
        let _txn = self.store.lock_txn();
        let mut rec = self.lock_record();
        let matches_task = matches!(
            &rec.phase,
            Phase::StageImplRunning { task_id: running, .. } if running == task_id
        );
        if !matches_task {
            return Ok(false);
        }
        let mut next = rec.clone();
        next.phase = Phase::Done;
        self.append_log(
            "auto_implement_complete",
            &next,
            serde_json::json!({
                "task_id": task_id,
                "succeeded": succeeded,
            }),
        )?;
        self.commit(&mut rec, next)?;
        Ok(true)
    }

    /// Enter the strict single-stage execution boundary for an internally managed implement.
    /// This intentionally does not manufacture review/overview/approval receipts: auto workflow
    /// is a lifecycle and scheduling constraint, not a claim that those human gates occurred.
    pub fn prepare_auto_implement(&self) -> Result<(), MachineError> {
        let _txn = self.store.lock_txn();
        let mut rec = self.lock_record();
        if rec.phase != Phase::Draft {
            return Err(MachineError::WrongPhase(format!("{:?}", rec.phase)));
        }
        let mut next = rec.clone();
        next.auto_managed = true;
        next.phase = Phase::StageReady { stage_id: 1 };
        self.append_log(
            "auto_implement_ready",
            &next,
            serde_json::json!({
                "mode": "strict_single_stage",
            }),
        )?;
        self.commit(&mut rec, next)
    }

    /// R2-3: roll back a workflow accept that advanced to an in-flight phase before the daemon
    /// could create/spawn the corresponding registry task (e.g. `create_session_with_id` failed
    /// on a duplicate id). Narrower than `abandon_in_flight`: it PRESERVES the attempt number and
    /// restores the exact pre-accept phase, and only when the named unspawned task is still the
    /// current in-flight task — so a synchronous accept→create failure cannot leave the workflow
    /// stuck in `StageImplRunning`/`StageReviewRunning` with no task.
    pub fn rollback_unspawned_accept(
        &self,
        task_id: &str,
        reason: &str,
    ) -> Result<(), MachineError> {
        enum RollbackTarget {
            PlanReview {
                remediation: bool,
            },
            Impl {
                stage_id: u32,
                attempt_id: u32,
            },
            Review {
                stage_id: u32,
                attempt_id: u32,
                impl_task_id: String,
                result_commit: String,
            },
        }

        let _txn = self.store.lock_txn();
        let mut rec = self.lock_record();

        let target = match &rec.phase {
            Phase::PlanReviewRunning {
                task_id: running_task_id,
                remediation,
            } if running_task_id == task_id => RollbackTarget::PlanReview {
                remediation: *remediation,
            },
            Phase::StageImplRunning {
                stage_id,
                attempt_id,
                task_id: running_task_id,
            } if running_task_id == task_id => RollbackTarget::Impl {
                stage_id: *stage_id,
                attempt_id: *attempt_id,
            },
            Phase::StageReviewRunning {
                stage_id,
                attempt_id,
                impl_task_id,
                result_commit,
                task_id: running_task_id,
            } if running_task_id == task_id => RollbackTarget::Review {
                stage_id: *stage_id,
                attempt_id: *attempt_id,
                impl_task_id: impl_task_id.clone(),
                result_commit: result_commit.clone(),
            },
            other => return Err(MachineError::WrongPhase(format!("{other:?}"))),
        };

        let mut next = rec.clone();
        match target {
            RollbackTarget::PlanReview { remediation } => {
                self.append_log(
                    "rollback_unspawned_accept",
                    &rec,
                    serde_json::json!({
                        "kind": "plan_review",
                        "task_id": task_id,
                        "remediation": remediation,
                        "reason": reason,
                    }),
                )?;
                next.phase = if remediation {
                    Phase::RemediationDraft
                } else {
                    Phase::Draft
                };
            }
            RollbackTarget::Impl {
                stage_id,
                attempt_id,
            } => {
                self.append_log(
                    "rollback_unspawned_accept",
                    &rec,
                    serde_json::json!({
                        "kind": "impl",
                        "stage_id": stage_id,
                        "attempt_id": attempt_id,
                        "task_id": task_id,
                        "reason": reason,
                    }),
                )?;
                next.next_attempt = attempt_id;
                next.phase = Phase::StageReady { stage_id };
            }
            RollbackTarget::Review {
                stage_id,
                attempt_id,
                impl_task_id,
                result_commit,
            } => {
                self.append_log(
                    "rollback_unspawned_accept",
                    &rec,
                    serde_json::json!({
                        "kind": "review",
                        "stage_id": stage_id,
                        "attempt_id": attempt_id,
                        "impl_task_id": impl_task_id,
                        "result_commit": result_commit,
                        "task_id": task_id,
                        "reason": reason,
                    }),
                )?;
                next.phase = Phase::StageImplRunning {
                    stage_id,
                    attempt_id,
                    task_id: impl_task_id,
                };
            }
        }

        self.commit(&mut rec, next)?;
        Ok(())
    }

    /// Record the stage review verdict (delta 5). SHIP writes the authoritative
    /// `Stage` receipt and advances (to the next stage, or `ReadyForPostexec` after the
    /// final stage), moving `expected_parent` to this stage's `result_commit`.
    /// FIX-FIRST writes an evidence-only `StageAttempt` receipt and returns to
    /// `StageReady{stage_id}` for the next attempt — the chain does NOT advance.
    pub fn record_stage_review(&self, verdict: Verdict) -> Result<(), MachineError> {
        self.record_stage_review_inner(verdict, None)
    }

    pub fn record_stage_review_for_task(
        &self,
        review_task_id: &str,
        verdict: Verdict,
    ) -> Result<(), MachineError> {
        self.record_stage_review_inner(verdict, Some(review_task_id))
    }

    fn record_stage_review_inner(
        &self,
        verdict: Verdict,
        required_review_task_id: Option<&str>,
    ) -> Result<(), MachineError> {
        let _txn = self.store.lock_txn();
        let mut rec = self.lock_record();
        let (stage_id, attempt_id, impl_task_id, result_commit, review_task_id) = match &rec.phase {
            Phase::StageReviewRunning {
                stage_id,
                attempt_id,
                impl_task_id,
                result_commit,
                task_id,
            } => (
                *stage_id,
                *attempt_id,
                impl_task_id.clone(),
                result_commit.clone(),
                task_id.clone(),
            ),
            other => return Err(MachineError::WrongPhase(format!("{other:?}"))),
        };
        if let Some(required) = required_review_task_id {
            if review_task_id != required {
                return Err(MachineError::BindingMismatch(
                    "stage_review_task_id".to_string(),
                ));
            }
        }

        let parent = rec.expected_parent.clone();
        let mut next = rec.clone();
        match verdict {
            Verdict::Ship => {
                let receipt = Receipt {
                    schema_version: SCHEMA_VERSION,
                    kind: ReceiptKind::Stage,
                    tuple: rec.tuple(),
                    stage_id: Some(stage_id),
                    attempt_id: Some(attempt_id),
                    parent_commit: Some(parent),
                    result_commit: Some(result_commit.clone()),
                    impl_task_id: Some(impl_task_id),
                    review_task_id: Some(review_task_id),
                    verdict: Some(Verdict::Ship),
                    created_at: unix_now(),
                    source: "stage-review".to_string(),
                };
                let stem = receipt.file_stem();
                self.store.put_receipt(&receipt)?;
                self.append_log_once(
                    &stem,
                    "stage_ship",
                    &rec,
                    serde_json::json!({ "stage_id": stage_id, "result_commit": result_commit }),
                )?;
                // Advance the chain: the next stage starts from this result commit
                // (both the authoritative parent and the next attempt parent).
                next.expected_parent = result_commit.clone();
                next.attempt_parent = result_commit;
                next.next_attempt = 1;
                next.phase = if stage_id >= rec.total_stages {
                    Phase::ReadyForPostexec
                } else {
                    Phase::StageReady {
                        stage_id: stage_id + 1,
                    }
                };
            }
            Verdict::FixFirst => {
                let receipt = Receipt {
                    schema_version: SCHEMA_VERSION,
                    kind: ReceiptKind::StageAttempt,
                    tuple: rec.tuple(),
                    stage_id: Some(stage_id),
                    attempt_id: Some(attempt_id),
                    parent_commit: Some(parent),
                    result_commit: Some(result_commit.clone()),
                    impl_task_id: Some(impl_task_id),
                    review_task_id: Some(review_task_id),
                    verdict: Some(Verdict::FixFirst),
                    created_at: unix_now(),
                    source: "stage-review".to_string(),
                };
                let stem = receipt.file_stem();
                self.store.put_receipt(&receipt)?;
                self.append_log_once(
                    &stem,
                    "stage_fix_first",
                    &rec,
                    serde_json::json!({ "stage_id": stage_id, "attempt_id": attempt_id }),
                )?;
                // Stay in the stage; the next attempt builds on THIS attempt's result
                // commit (which is the real git HEAD), while the authoritative
                // expected_parent stays anchored to the stage's start (F3.1).
                next.attempt_parent = result_commit;
                next.next_attempt = attempt_id + 1;
                next.phase = Phase::StageReady { stage_id };
            }
        }
        self.commit(&mut rec, next)?;
        Ok(())
    }

    // --- post-exec hard gate + remediation ------------------------------------

    /// Record the post-exec overview (hard gate). SHIP writes the `FinalOverview`
    /// receipt and completes the workflow; FIX-FIRST writes a `PostexecOverview`
    /// FIX-FIRST receipt and enters `RemediationDraft` (delta 12).
    pub fn record_postexec_overview(
        &self,
        verdict: Verdict,
        observed_plan_revision: &str,
        source: &str,
    ) -> Result<(), MachineError> {
        self.record_postexec_overview_inner(verdict, observed_plan_revision, source, None)
    }

    /// Phase 0c item 3 (FIX-FIRST): the operator path. Binds the verdict to the SAME overview task
    /// the accept boundary reserved (`pending_overview == Some({PostExec, task_id})`) and clears the
    /// marker before advancing.
    pub fn record_postexec_overview_for_task(
        &self,
        task_id: &str,
        verdict: Verdict,
        observed_plan_revision: &str,
        source: &str,
    ) -> Result<(), MachineError> {
        self.record_postexec_overview_inner(verdict, observed_plan_revision, source, Some(task_id))
    }

    fn record_postexec_overview_inner(
        &self,
        verdict: Verdict,
        observed_plan_revision: &str,
        source: &str,
        required_task_id: Option<&str>,
    ) -> Result<(), MachineError> {
        let _txn = self.store.lock_txn();
        let mut rec = self.lock_record();
        if rec.phase != Phase::ReadyForPostexec {
            return Err(MachineError::WrongPhase(format!("{:?}", rec.phase)));
        }
        // R2-7: the post-exec overview is an approval-bound gate — refuse if the plan
        // revision observed in the worktree drifted from the approved one.
        rec.require_plan_revision(observed_plan_revision)?;
        // Operator path: the verdict must name the pending (accepted/reserved) overview task.
        if let Some(required) = required_task_id {
            match &rec.pending_overview {
                Some(p) if p.phase == OverviewPhase::PostExec && p.task_id == required => {}
                _ => {
                    return Err(MachineError::BindingMismatch(
                        "postexec_overview_task_id".to_string(),
                    ))
                }
            }
        }
        let mut next = rec.clone();
        // The overview run is done (either verdict), so clear the in-flight marker on the bound path.
        if required_task_id.is_some() {
            next.pending_overview = None;
        }
        match verdict {
            Verdict::Ship => {
                let receipt =
                    self.base_receipt(&rec, ReceiptKind::FinalOverview, Verdict::Ship, source);
                let stem = receipt.file_stem();
                self.store.put_receipt(&receipt)?;
                self.append_log_once(&stem, "final_overview_ship", &rec, serde_json::json!({}))?;
                next.phase = Phase::Done;
            }
            Verdict::FixFirst => {
                let receipt = self.base_receipt(
                    &rec,
                    ReceiptKind::PostexecOverview,
                    Verdict::FixFirst,
                    source,
                );
                let stem = receipt.file_stem();
                self.store.put_receipt(&receipt)?;
                self.append_log_once(
                    &stem,
                    "postexec_overview_fix_first",
                    &rec,
                    serde_json::json!({}),
                )?;
                next.phase = Phase::RemediationDraft;
            }
        }
        self.commit(&mut rec, next)?;
        Ok(())
    }

    /// Start a remediation: a NEW approval epoch with a new plan revision/baseline
    /// (delta 12). The prior approval is NOT reused even if the plan text is unchanged;
    /// the workflow returns to `Draft` to re-run review -> preexec -> approval.
    pub fn begin_remediation(
        &self,
        new_plan_revision: &str,
        new_baseline_commit: &str,
    ) -> Result<u64, MachineError> {
        let _txn = self.store.lock_txn();
        let mut rec = self.lock_record();
        if rec.phase != Phase::RemediationDraft {
            return Err(MachineError::WrongPhase(format!("{:?}", rec.phase)));
        }
        let mut next = rec.clone();
        next.approval_epoch += 1;
        next.plan_revision = new_plan_revision.to_string();
        next.baseline_commit = new_baseline_commit.to_string();
        next.expected_parent = new_baseline_commit.to_string();
        // R2-8: the next attempt parent must also reset to the new baseline, or the first
        // stage of the remediated workflow would deadlock on the stale attempt_parent.
        next.attempt_parent = new_baseline_commit.to_string();
        next.next_attempt = 1;
        next.phase = Phase::Draft;
        // A new epoch starts clean: any in-flight overview marker is dropped.
        next.pending_overview = None;
        let epoch = next.approval_epoch;
        self.append_log(
            "begin_remediation",
            &next,
            serde_json::json!({ "approval_epoch": epoch }),
        )?;
        self.commit(&mut rec, next)?;
        Ok(epoch)
    }

    /// (Re-)activate THIS machine's workflow with a fresh `Draft` at epoch 0 and the given
    /// plan/baseline/stages. A machine is bound to ONE id, so `workflow_id` MUST equal this
    /// machine's id (activating a *different* id is the `WorkflowRegistry`'s job). The
    /// `Phase::Draft | Done` guard refuses to clobber a workflow that is mid-flight, so a
    /// submitted review/implementation is never orphaned from its workflow state.
    pub fn activate_new_workflow(
        &self,
        workflow_id: &str,
        plan_revision: &str,
        baseline_commit: &str,
        total_stages: u32,
    ) -> Result<(), MachineError> {
        let _txn = self.store.lock_txn();
        let mut rec = self.lock_record();
        if workflow_id != self.workflow_id {
            // A machine only ever owns its own id; the registry routes activation by id.
            return Err(MachineError::BindingMismatch(
                "activate workflow_id does not match this machine".to_string(),
            ));
        }
        match rec.phase {
            Phase::Draft | Phase::Done => {}
            ref other => return Err(MachineError::WrongPhase(format!("{other:?}"))),
        }
        let next = WorkflowRecord {
            schema_version: SCHEMA_VERSION,
            workflow_id: workflow_id.to_string(),
            approval_epoch: 0,
            plan_revision: plan_revision.to_string(),
            baseline_commit: baseline_commit.to_string(),
            total_stages,
            expected_parent: baseline_commit.to_string(),
            attempt_parent: baseline_commit.to_string(),
            next_attempt: 1,
            phase: Phase::Draft,
            pending_overview: None,
            auto_managed: false,
        };
        self.append_log(
            "activate_workflow",
            &rec,
            serde_json::json!({
                "new_workflow_id": workflow_id,
                "new_plan_revision": plan_revision,
                "new_baseline_commit": baseline_commit,
                "new_total_stages": total_stages,
            }),
        )?;
        self.commit(&mut rec, next)?;
        Ok(())
    }

    // --- helpers --------------------------------------------------------------

    fn base_receipt(
        &self,
        rec: &WorkflowRecord,
        kind: ReceiptKind,
        verdict: Verdict,
        source: &str,
    ) -> Receipt {
        Receipt {
            schema_version: SCHEMA_VERSION,
            kind,
            tuple: rec.tuple(),
            stage_id: None,
            attempt_id: None,
            parent_commit: None,
            result_commit: None,
            impl_task_id: None,
            review_task_id: None,
            verdict: Some(verdict),
            created_at: unix_now(),
            source: source.to_string(),
        }
    }

    fn append_log(
        &self,
        event: &str,
        rec: &WorkflowRecord,
        mut detail: serde_json::Value,
    ) -> Result<(), MachineError> {
        if let Some(obj) = detail.as_object_mut() {
            obj.insert("workflow_id".to_string(), rec.workflow_id.clone().into());
            obj.insert("approval_epoch".to_string(), rec.approval_epoch.into());
        }
        self.store.append_log(event, unix_now(), detail)?;
        Ok(())
    }

    /// Idempotent log for a receipt-writing transition (R2-1): keyed by the receipt
    /// stem, so a crash-resumed transition logs exactly once — never advancing state
    /// with the accepted transition missing from the audit log.
    fn append_log_once(
        &self,
        transition_id: &str,
        event: &str,
        rec: &WorkflowRecord,
        mut detail: serde_json::Value,
    ) -> Result<(), MachineError> {
        if let Some(obj) = detail.as_object_mut() {
            obj.insert("workflow_id".to_string(), rec.workflow_id.clone().into());
            obj.insert("approval_epoch".to_string(), rec.approval_epoch.into());
        }
        self.store
            .append_log_once(transition_id, event, unix_now(), detail)?;
        Ok(())
    }

    fn lock_record(&self) -> std::sync::MutexGuard<'_, WorkflowRecord> {
        self.record.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Durably commit a record mutation (review R1-f3): write the NEXT state to the store
    /// FIRST, and only swap it into the shared in-memory record on success. If the store
    /// write fails the in-memory record is left untouched, so the lease verifier — which
    /// reads the in-memory `snapshot()` under the store lock — can never accept against a
    /// state that was not durably committed. Receipts/log entries are written by the caller
    /// BEFORE this (they are evidence; a receipt present with state not yet advanced is the
    /// safe direction and the log is idempotent on resume).
    fn commit(&self, rec: &mut WorkflowRecord, next: WorkflowRecord) -> Result<(), MachineError> {
        self.store.write_state(&self.workflow_id, &next)?;
        *rec = next;
        Ok(())
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_store() -> Arc<WorkflowStore> {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "webai-wf-machine-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        Arc::new(WorkflowStore::open(dir).unwrap())
    }

    fn machine(total_stages: u32) -> WorkflowMachine {
        WorkflowMachine::open_or_create(temp_store(), "wf1", "plan-r1", "base0", total_stages)
            .unwrap()
    }

    #[test]
    fn open_existing_loads_a_persisted_workflow_or_errors_when_absent() {
        // The daemon enforces an already-created workflow; it never mints a fresh Draft.
        let store = temp_store();
        assert!(matches!(
            WorkflowMachine::open_existing_for(store.clone(), "wf1"),
            Err(MachineError::NoActiveWorkflow)
        ));
        // Once a workflow exists, open_existing_for loads its persisted state by id.
        let created =
            WorkflowMachine::open_or_create(store.clone(), "wf1", "plan-r1", "base0", 2).unwrap();
        created.record_plan_review(Verdict::Ship, "review").unwrap();
        let loaded = WorkflowMachine::open_existing_for(store.clone(), "wf1").unwrap();
        assert_eq!(loaded.snapshot().phase, Phase::PlanReviewShip);
        assert_eq!(loaded.snapshot().total_stages, 2);
        // A different id has no state-<id>.json → still fail-closed (isolation).
        assert!(matches!(
            WorkflowMachine::open_existing_for(store, "wf-other"),
            Err(MachineError::NoActiveWorkflow)
        ));
    }

    /// Review R1-f3: a transition whose durable store write fails must NOT advance the
    /// shared in-memory record (the verifier reads that snapshot, so it could otherwise
    /// accept against a state that was never committed to disk). Drive to StageReady{1},
    /// make the store root unwritable so `write_state`'s temp-create fails, attempt a
    /// transition, and assert BOTH the in-memory snapshot and the on-disk state are still
    /// StageReady{1}. With the pre-fix "mutate-then-write" code the in-memory phase would
    /// have advanced to StageImplRunning while disk stayed behind.
    #[cfg(unix)]
    #[test]
    fn a_failed_store_write_does_not_advance_the_in_memory_record() {
        use std::os::unix::fs::PermissionsExt;
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "webai-wf-faulty-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let store = Arc::new(WorkflowStore::open(dir.clone()).unwrap());
        let m = WorkflowMachine::open_or_create(store, "wf1", "plan-r1", "base0", 1).unwrap();
        approve(&m); // -> StageReady{1}
        assert_eq!(m.snapshot().phase, Phase::StageReady { stage_id: 1 });

        // Make the store root read-only so a new temp file (write_state) cannot be created.
        let ro = std::fs::Permissions::from_mode(0o555);
        std::fs::set_permissions(&dir, ro).unwrap();

        let result = m.begin_stage_impl(1, "impl-1", "base0", true, "plan-r1");
        // Restore write permission BEFORE asserting so the temp dir can be cleaned up and a
        // fresh reader can open the store.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(
            result.is_err(),
            "the store-write failure must surface as an error"
        );
        assert_eq!(
            m.snapshot().phase,
            Phase::StageReady { stage_id: 1 },
            "in-memory record must not advance when the durable write failed"
        );
        // A fresh reader (disk) must also still be StageReady{1}: in-memory never got ahead.
        let reloaded =
            WorkflowMachine::open_existing_for(Arc::new(WorkflowStore::open(dir).unwrap()), "wf1")
                .unwrap();
        assert_eq!(reloaded.snapshot().phase, Phase::StageReady { stage_id: 1 });
    }

    /// Drive the pre-exec gates to `StageReady{1}`.
    fn approve(m: &WorkflowMachine) {
        m.record_plan_review(Verdict::Ship, "review").unwrap();
        m.record_preexec_overview(Verdict::Ship, "overview")
            .unwrap();
        m.record_human_approval("exit-plan-mode").unwrap();
    }

    #[test]
    fn plan_review_running_records_ship_and_fix_first_to_the_right_phase() {
        let m = machine(1);
        m.begin_plan_review("pr-1").unwrap();
        assert_eq!(
            m.snapshot().phase,
            Phase::PlanReviewRunning {
                task_id: "pr-1".to_string(),
                remediation: false,
            }
        );
        m.record_plan_review(Verdict::FixFirst, "review").unwrap();
        assert_eq!(m.snapshot().phase, Phase::Draft);

        m.begin_plan_review("pr-2").unwrap();
        m.record_plan_review(Verdict::Ship, "review").unwrap();
        assert_eq!(m.snapshot().phase, Phase::PlanReviewShip);
    }

    #[test]
    fn remediation_draft_must_begin_remediation_before_plan_review() {
        let m = machine(1);
        approve(&m);
        ship_stage(&m, 1, "base0", "c1");
        m.record_postexec_overview(Verdict::FixFirst, "plan-r1", "post")
            .unwrap();
        assert_eq!(m.snapshot().phase, Phase::RemediationDraft);
        assert!(matches!(
            m.begin_plan_review("pr-r"),
            Err(MachineError::WrongPhase(_))
        ));

        m.begin_remediation("plan-r2", "rem-base").unwrap();
        assert_eq!(m.snapshot().phase, Phase::Draft);
        m.begin_plan_review("pr-r").unwrap();
        m.record_plan_review(Verdict::FixFirst, "review").unwrap();
        assert_eq!(m.snapshot().phase, Phase::Draft);
    }

    #[test]
    fn activate_new_workflow_resets_same_id_rejects_foreign_id_and_in_flight() {
        let m = machine(1); // wf1, Draft
                            // Re-activating THIS machine's OWN id from idle Draft resets it to a fresh Draft
                            // with the new plan/baseline/stages (a machine is bound to one id; switching to a
                            // different id is the registry's job — see WorkflowRegistry).
        m.activate_new_workflow("wf1", "plan-r2", "base2", 2)
            .unwrap();
        let rec = m.snapshot();
        assert_eq!(rec.workflow_id, "wf1");
        assert_eq!(rec.plan_revision, "plan-r2");
        assert_eq!(rec.baseline_commit, "base2");
        assert_eq!(rec.total_stages, 2);
        assert_eq!(rec.phase, Phase::Draft);

        // A foreign id is rejected: a machine never mutates another workflow's state.
        assert!(matches!(
            m.activate_new_workflow("wf2", "plan-r3", "base3", 1),
            Err(MachineError::BindingMismatch(_))
        ));

        // An in-flight workflow is not clobbered (Draft|Done guard).
        m.begin_plan_review("pr-in-flight").unwrap();
        assert!(matches!(
            m.activate_new_workflow("wf1", "plan-r3", "base3", 1),
            Err(MachineError::WrongPhase(_))
        ));
        assert_eq!(m.snapshot().plan_revision, "plan-r2");
    }

    #[test]
    fn activate_new_workflow_rejects_mid_gate_phases() {
        let m = machine(1);
        m.record_plan_review(Verdict::Ship, "review").unwrap();
        assert_eq!(m.snapshot().phase, Phase::PlanReviewShip);
        assert!(matches!(
            m.activate_new_workflow("wf1", "plan-mid", "base-mid", 1),
            Err(MachineError::WrongPhase(_))
        ));

        m.record_preexec_overview(Verdict::Ship, "overview")
            .unwrap();
        assert_eq!(m.snapshot().phase, Phase::PreexecOverviewShip);
        assert!(matches!(
            m.activate_new_workflow("wf1", "plan-mid2", "base-mid2", 1),
            Err(MachineError::WrongPhase(_))
        ));
    }

    /// Run one passing stage: impl @parent -> review SHIP -> result_commit.
    fn ship_stage(m: &WorkflowMachine, stage: u32, parent: &str, result: &str) {
        m.begin_stage_impl(stage, &format!("impl-{stage}"), parent, true, "plan-r1")
            .unwrap();
        m.begin_stage_review(
            stage,
            &format!("impl-{stage}"),
            result,
            result, // observed_head == result_commit
            true,
            "plan-r1",
            &format!("rev-{stage}"),
        )
        .unwrap();
        m.record_stage_review(Verdict::Ship).unwrap();
    }

    #[test]
    fn happy_path_single_stage_reaches_done() {
        let m = machine(1);
        approve(&m);
        assert_eq!(m.snapshot().phase, Phase::StageReady { stage_id: 1 });
        ship_stage(&m, 1, "base0", "c1");
        assert_eq!(m.snapshot().phase, Phase::ReadyForPostexec);
        m.record_postexec_overview(Verdict::Ship, "plan-r1", "final")
            .unwrap();
        assert_eq!(m.snapshot().phase, Phase::Done);
        // The chain has the expected receipts.
        let kinds: Vec<_> = m
            .store
            .list_receipts()
            .unwrap()
            .into_iter()
            .map(|r| r.kind)
            .collect();
        assert!(kinds.contains(&ReceiptKind::PlanReview));
        assert!(kinds.contains(&ReceiptKind::HumanApproval));
        assert!(kinds.contains(&ReceiptKind::Stage));
        assert!(kinds.contains(&ReceiptKind::FinalOverview));
    }

    #[test]
    fn stage_base_case_uses_baseline_then_prev_result() {
        // delta 4: stage 1 from baseline, stage 2 from stage 1's result.
        let m = machine(2);
        approve(&m);
        ship_stage(&m, 1, "base0", "c1");
        assert_eq!(m.snapshot().expected_parent, "c1");
        assert_eq!(m.snapshot().phase, Phase::StageReady { stage_id: 2 });
        ship_stage(&m, 2, "c1", "c2");
        assert_eq!(m.snapshot().phase, Phase::ReadyForPostexec);
    }

    #[test]
    fn begin_stage_rejects_wrong_parent_and_dirty_tree() {
        let m = machine(1);
        approve(&m);
        assert!(matches!(
            m.begin_stage_impl(1, "impl-1", "WRONG", true, "plan-r1"),
            Err(MachineError::UnexpectedParent { .. })
        ));
        assert!(matches!(
            m.begin_stage_impl(1, "impl-1", "base0", false, "plan-r1"),
            Err(MachineError::DirtyTree)
        ));
        // The failed gate did not advance the phase.
        assert_eq!(m.snapshot().phase, Phase::StageReady { stage_id: 1 });
    }

    #[test]
    fn fix_first_review_stays_in_stage_and_writes_attempt_receipt() {
        // delta 5: a FIX-FIRST review does NOT advance; it records an attempt receipt
        // and bumps the attempt counter.
        let m = machine(1);
        approve(&m);
        // Attempt 1 builds on the baseline and commits c1a.
        m.begin_stage_impl(1, "impl-1", "base0", true, "plan-r1")
            .unwrap();
        m.begin_stage_review(1, "impl-1", "c1a", "c1a", true, "plan-r1", "rev-1a")
            .unwrap();
        m.record_stage_review(Verdict::FixFirst).unwrap();
        assert_eq!(m.snapshot().phase, Phase::StageReady { stage_id: 1 });
        assert_eq!(m.snapshot().next_attempt, 2);
        assert_eq!(m.snapshot().expected_parent, "base0"); // authoritative parent NOT advanced
                                                           // F3.1: the next attempt builds on the failed attempt's real HEAD (c1a).
        assert_eq!(m.snapshot().attempt_parent, "c1a");

        let receipts = m.store.list_receipts().unwrap();
        assert!(receipts
            .iter()
            .any(|r| r.kind == ReceiptKind::StageAttempt && r.attempt_id == Some(1)));
        assert!(!receipts.iter().any(|r| r.kind == ReceiptKind::Stage));

        // Attempt 2 must start from c1a (the real HEAD), NOT the baseline — proving the
        // FIX-FIRST loop does not deadlock against git.
        assert!(matches!(
            m.begin_stage_impl(1, "impl-1b", "base0", true, "plan-r1"),
            Err(MachineError::UnexpectedParent { .. })
        ));
        m.begin_stage_impl(1, "impl-1b", "c1a", true, "plan-r1")
            .unwrap();
        assert_eq!(m.snapshot().phase.clone(), {
            Phase::StageImplRunning {
                stage_id: 1,
                attempt_id: 2,
                task_id: "impl-1b".to_string(),
            }
        });
        m.begin_stage_review(1, "impl-1b", "c1b", "c1b", true, "plan-r1", "rev-1b")
            .unwrap();
        m.record_stage_review(Verdict::Ship).unwrap();
        assert_eq!(m.snapshot().phase, Phase::ReadyForPostexec);
        assert_eq!(m.snapshot().expected_parent, "c1b");
    }

    #[test]
    fn begin_stage_review_rejects_a_forged_result_commit_or_dirty_tree() {
        // F3.4 (D8 cooperative claim): the SUPPLIED claim is cross-checked — the claimed
        // result_commit must equal the SUPPLIED observed HEAD and the SUPPLIED tree must be clean.
        // (This cross-checks the operator-driver's own claim; it is NOT daemon observation.)
        let m = machine(1);
        approve(&m);
        m.begin_stage_impl(1, "impl-1", "base0", true, "plan-r1")
            .unwrap();
        // Claimed result "evil" but observed HEAD is "c1" → rejected.
        assert!(matches!(
            m.begin_stage_review(1, "impl-1", "evil", "c1", true, "plan-r1", "rev-1"),
            Err(MachineError::UnexpectedParent { .. })
        ));
        // Correct result but a dirty tree → rejected.
        assert!(matches!(
            m.begin_stage_review(1, "impl-1", "c1", "c1", false, "plan-r1", "rev-1"),
            Err(MachineError::DirtyTree)
        ));
    }

    #[test]
    fn abandon_in_flight_recovers_a_crashed_running_phase() {
        // F3.3: a crashed in-flight task must not wedge the workflow.
        let m = machine(1);
        approve(&m);
        m.begin_stage_impl(1, "impl-1", "base0", true, "plan-r1")
            .unwrap();
        m.abandon_in_flight("impl task crashed").unwrap();
        let snap = m.snapshot();
        assert_eq!(snap.phase, Phase::StageReady { stage_id: 1 });
        assert_eq!(snap.next_attempt, 2);
        assert_eq!(snap.attempt_parent, "base0"); // reset to the authoritative stage parent

        // A fresh attempt can proceed (no deadlock).
        m.begin_stage_impl(1, "impl-2", "base0", true, "plan-r1")
            .unwrap();
        assert!(matches!(
            m.snapshot().phase,
            Phase::StageImplRunning { attempt_id: 2, .. }
        ));
        // A review can likewise be abandoned, and abandon is invalid from a settled phase.
        m.begin_stage_review(1, "impl-2", "c2", "c2", true, "plan-r1", "rev-2")
            .unwrap();
        m.abandon_in_flight("review task crashed").unwrap();
        assert_eq!(m.snapshot().phase, Phase::StageReady { stage_id: 1 });
        assert!(matches!(
            m.abandon_in_flight("nothing in flight"),
            Err(MachineError::WrongPhase(_))
        ));
    }

    #[test]
    fn out_of_order_transitions_are_rejected() {
        let m = machine(1);
        // Cannot begin a stage before approval.
        assert!(matches!(
            m.begin_stage_impl(1, "impl-1", "base0", true, "plan-r1"),
            Err(MachineError::WrongPhase(_))
        ));
        // Cannot approve before the gates.
        assert!(matches!(
            m.record_human_approval("x"),
            Err(MachineError::WrongPhase(_))
        ));
    }

    #[test]
    fn wrong_stage_id_is_rejected() {
        let m = machine(2);
        approve(&m);
        assert!(matches!(
            m.begin_stage_impl(2, "impl-2", "base0", true, "plan-r1"),
            Err(MachineError::WrongStage {
                got: 2,
                expected: 1
            })
        ));
    }

    #[test]
    fn remediation_starts_a_new_epoch_and_returns_to_draft() {
        // delta 12: post-exec FIX-FIRST -> remediation -> new epoch -> re-run gates.
        let m = machine(1);
        approve(&m);
        ship_stage(&m, 1, "base0", "c1");
        m.record_postexec_overview(Verdict::FixFirst, "plan-r1", "final")
            .unwrap();
        assert_eq!(m.snapshot().phase, Phase::RemediationDraft);
        let new_epoch = m.begin_remediation("plan-r2", "c1").unwrap();
        assert_eq!(new_epoch, 1);
        let snap = m.snapshot();
        assert_eq!(snap.phase, Phase::Draft);
        assert_eq!(snap.approval_epoch, 1);
        assert_eq!(snap.plan_revision, "plan-r2");
        assert_eq!(snap.baseline_commit, "c1");
        assert_eq!(snap.expected_parent, "c1");

        // The new-epoch human approval receipt has a DISTINCT identity from epoch 0
        // (delta 12: approval is not reused).
        m.record_plan_review(Verdict::Ship, "review").unwrap();
        m.record_preexec_overview(Verdict::Ship, "overview")
            .unwrap();
        m.record_human_approval("exit-plan-mode").unwrap();
        let approvals: Vec<_> = m
            .store
            .list_receipts()
            .unwrap()
            .into_iter()
            .filter(|r| r.kind == ReceiptKind::HumanApproval)
            .collect();
        assert_eq!(approvals.len(), 2);
        assert!(approvals.iter().any(|r| r.tuple.approval_epoch == 0));
        assert!(approvals.iter().any(|r| r.tuple.approval_epoch == 1));
    }

    #[test]
    fn fix_first_plan_review_stays_in_draft() {
        let m = machine(1);
        m.record_plan_review(Verdict::FixFirst, "review").unwrap();
        assert_eq!(m.snapshot().phase, Phase::Draft);
        // No plan-review SHIP receipt was written.
        assert!(!m
            .store
            .list_receipts()
            .unwrap()
            .iter()
            .any(|r| r.kind == ReceiptKind::PlanReview));
    }

    #[test]
    fn state_survives_reopen() {
        let store = temp_store();
        {
            let m = WorkflowMachine::open_or_create(store.clone(), "wf1", "plan-r1", "base0", 2)
                .unwrap();
            approve(&m);
            ship_stage(&m, 1, "base0", "c1");
        }
        // Reopen: the persisted phase + expected_parent are recovered (delta 7).
        let m = WorkflowMachine::open_or_create(store, "wf1", "plan-r1", "base0", 2).unwrap();
        assert_eq!(m.snapshot().phase, Phase::StageReady { stage_id: 2 });
        assert_eq!(m.snapshot().expected_parent, "c1");
        // ...and the chain continues cleanly.
        ship_stage(&m, 2, "c1", "c2");
        assert_eq!(m.snapshot().phase, Phase::ReadyForPostexec);
    }

    #[test]
    fn transition_resumes_after_a_crash_between_receipt_and_state() {
        // F1.1: a crash AFTER the receipt is written but BEFORE the state advances must
        // be resumable — the retry rebuilds the receipt with a fresh created_at, which
        // is now treated as idempotent rather than a wedging create-once conflict.
        let store = temp_store();
        let m =
            WorkflowMachine::open_or_create(store.clone(), "wf1", "plan-r1", "base0", 1).unwrap();
        m.record_plan_review(Verdict::Ship, "review").unwrap();
        m.record_preexec_overview(Verdict::Ship, "overview")
            .unwrap();

        // Simulate the half-applied transition: the human-approval receipt exists (with
        // an OLD timestamp) but the phase is still PreexecOverviewShip.
        let pre = Receipt {
            schema_version: SCHEMA_VERSION,
            kind: ReceiptKind::HumanApproval,
            tuple: m.snapshot().tuple(),
            stage_id: None,
            attempt_id: None,
            parent_commit: None,
            result_commit: None,
            impl_task_id: None,
            review_task_id: None,
            verdict: Some(Verdict::Ship),
            created_at: 1,
            source: "exit-plan-mode".to_string(),
        };
        store.put_receipt(&pre).unwrap();
        assert_eq!(m.snapshot().phase, Phase::PreexecOverviewShip);

        // Resume the transition: it must complete, not fail as a conflict.
        m.record_human_approval("exit-plan-mode").unwrap();
        assert_eq!(m.snapshot().phase, Phase::StageReady { stage_id: 1 });
        // Exactly one approval receipt — no duplicate from the resume.
        let approvals = store
            .list_receipts()
            .unwrap()
            .into_iter()
            .filter(|r| r.kind == ReceiptKind::HumanApproval)
            .count();
        assert_eq!(approvals, 1);
        // R2-1: the resume ADDS the human_approval log entry (the crash landed before it
        // was written), so the audit log is not missing the accepted transition — and it
        // appears exactly once.
        let human_logs = store
            .read_log()
            .unwrap()
            .into_iter()
            .filter(|e| e.event == "human_approval")
            .count();
        assert_eq!(human_logs, 1);
    }

    #[test]
    fn approval_bound_gates_reject_a_changed_plan_revision() {
        // R2-7: stage begin + result acceptance must refuse to advance if the worktree's
        // observed plan revision drifted from the approved one.
        let m = machine(1);
        approve(&m);
        assert!(matches!(
            m.begin_stage_impl(1, "impl-1", "base0", true, "plan-CHANGED"),
            Err(MachineError::PlanRevisionChanged { .. })
        ));
        // Correct plan revision proceeds.
        m.begin_stage_impl(1, "impl-1", "base0", true, "plan-r1")
            .unwrap();
        // A drifted plan at result acceptance is rejected too.
        assert!(matches!(
            m.begin_stage_review(1, "impl-1", "c1", "c1", true, "plan-CHANGED", "rev-1"),
            Err(MachineError::PlanRevisionChanged { .. })
        ));
    }

    #[test]
    fn remediation_resets_attempt_parent_so_the_next_stage_can_begin() {
        // R2-8: after a remediation, begin_stage_impl from the NEW baseline must work —
        // attempt_parent has to track the new baseline, not the old result.
        let m = machine(1);
        approve(&m);
        ship_stage(&m, 1, "base0", "c1");
        m.record_postexec_overview(Verdict::FixFirst, "plan-r1", "final")
            .unwrap();
        m.begin_remediation("plan-r2", "rem-base").unwrap();
        assert_eq!(m.snapshot().attempt_parent, "rem-base");
        // Re-approve under the new epoch/plan, then a stage can begin from rem-base.
        m.record_plan_review(Verdict::Ship, "review").unwrap();
        m.record_preexec_overview(Verdict::Ship, "overview")
            .unwrap();
        m.record_human_approval("exit-plan-mode").unwrap();
        m.begin_stage_impl(1, "impl-r", "rem-base", true, "plan-r2")
            .unwrap();
        assert!(matches!(
            m.snapshot().phase,
            Phase::StageImplRunning { stage_id: 1, .. }
        ));
    }

    #[test]
    fn force_reset_to_draft_unsticks_an_idle_non_terminal_phase_and_audits_the_reason() {
        // Item 5: an IDLE non-terminal phase (PlanReviewShip) that abandon_in_flight refuses to
        // touch can be force-reset to a clean Draft, with the reason + from-phase audited.
        let m = machine(2);
        m.record_plan_review(Verdict::Ship, "review").unwrap();
        assert_eq!(m.snapshot().phase, Phase::PlanReviewShip);
        // abandon_in_flight does NOT cover an idle phase.
        assert!(matches!(
            m.abandon_in_flight("not in flight"),
            Err(MachineError::WrongPhase(_))
        ));
        assert_eq!(m.snapshot().approval_epoch, 0);
        // force_reset_to_draft does.
        m.force_reset_to_draft("operator unwedge").unwrap();
        let snap = m.snapshot();
        assert_eq!(snap.phase, Phase::Draft);
        assert_eq!(snap.expected_parent, "base0");
        assert_eq!(snap.attempt_parent, "base0");
        assert_eq!(snap.next_attempt, 1);
        // BLOCKING-2: the epoch is bumped so pre-reset leases (old epoch) no longer verify.
        assert_eq!(snap.approval_epoch, 1);
        // The audit log names the from-phase, the reason, the new epoch, and the workflow_id.
        let entry = m
            .store
            .read_log()
            .unwrap()
            .into_iter()
            .find(|e| e.event == "force_reset_to_draft")
            .expect("force_reset_to_draft is audited");
        assert_eq!(entry.detail["from_phase"], "PlanReviewShip");
        assert_eq!(entry.detail["reason"], "operator unwedge");
        assert_eq!(entry.detail["approval_epoch"], 1);
        assert_eq!(entry.detail["workflow_id"], "wf1");
    }

    #[test]
    fn force_reset_to_draft_resets_a_mid_chain_stage_ready_phase() {
        // Item 5: a wedged StageReady (mid-chain, expected_parent advanced) resets to a clean
        // Draft anchored back on the baseline.
        let m = machine(2);
        approve(&m);
        ship_stage(&m, 1, "base0", "c1");
        assert_eq!(m.snapshot().phase, Phase::StageReady { stage_id: 2 });
        assert_eq!(m.snapshot().expected_parent, "c1");
        assert_eq!(m.snapshot().approval_epoch, 0);
        m.force_reset_to_draft("stuck stage 2").unwrap();
        let snap = m.snapshot();
        assert_eq!(snap.phase, Phase::Draft);
        assert_eq!(snap.expected_parent, "base0");
        assert_eq!(snap.attempt_parent, "base0");
        // BLOCKING-2: the epoch is bumped.
        assert_eq!(snap.approval_epoch, 1);
    }

    #[test]
    fn force_reset_to_draft_refuses_a_done_workflow() {
        // Item 5: a completed (Done) workflow is NOT force-resettable — use activate to start fresh.
        let m = machine(1);
        approve(&m);
        ship_stage(&m, 1, "base0", "c1");
        m.record_postexec_overview(Verdict::Ship, "plan-r1", "final")
            .unwrap();
        assert_eq!(m.snapshot().phase, Phase::Done);
        assert!(matches!(
            m.force_reset_to_draft("cannot reset done"),
            Err(MachineError::WrongPhase(_))
        ));
        assert_eq!(m.snapshot().phase, Phase::Done);
    }

    #[test]
    fn open_rejects_a_future_schema_version_but_accepts_current_and_past() {
        // Item 6: a state file declaring a schema NEWER than this binary fails closed on load;
        // a record at the current SCHEMA_VERSION loads fine (so live v1 states keep working).
        let store = temp_store();
        // Seed a normal workflow, then forge a FUTURE schema version into its state file.
        let m =
            WorkflowMachine::open_or_create(store.clone(), "wf1", "plan-r1", "base0", 1).unwrap();
        let mut future = m.snapshot();
        future.schema_version = SCHEMA_VERSION + 1;
        store.write_state("wf1", &future).unwrap();
        // open_existing_for fails closed with the clear version error. (`WorkflowMachine` is not
        // `Debug`, so match the Result directly rather than `.unwrap_err()`.)
        let opened = WorkflowMachine::open_existing_for(store.clone(), "wf1");
        assert!(matches!(
            opened,
            Err(MachineError::UnsupportedSchema { found, supported })
                if found == SCHEMA_VERSION + 1 && supported == SCHEMA_VERSION
        ));
        // open_or_create on the same future file fails closed too.
        assert!(matches!(
            WorkflowMachine::open_or_create(store.clone(), "wf1", "plan-r1", "base0", 1),
            Err(MachineError::UnsupportedSchema { .. })
        ));
        // Restore the current version: it loads cleanly.
        let mut current = future.clone();
        current.schema_version = SCHEMA_VERSION;
        store.write_state("wf1", &current).unwrap();
        let loaded = WorkflowMachine::open_existing_for(store, "wf1").unwrap();
        assert_eq!(loaded.snapshot().schema_version, SCHEMA_VERSION);
    }

    #[test]
    fn future_schema_fails_closed_even_when_the_typed_shape_changed() {
        // BLOCKING-3: the version gate preflights schema_version from RAW JSON before the typed
        // deserialize, so a future state whose shape no longer matches WorkflowRecord still fails
        // closed with UnsupportedSchema (not a generic serde error). Write a state file that is a
        // valid object carrying a future schema_version but otherwise NOT a WorkflowRecord.
        let store = temp_store();
        let raw = format!(
            r#"{{"schema_version":{},"totally_different_shape":true,"x":[1,2,3]}}"#,
            SCHEMA_VERSION + 5
        );
        // `write_state` serializes a typed value; write the raw bytes directly via the store path
        // to simulate an on-disk future-version file. `read_state_bytes` reads them back verbatim.
        store
            .write_state(
                "wf-future",
                &serde_json::from_str::<serde_json::Value>(&raw).unwrap(),
            )
            .unwrap();
        let opened = WorkflowMachine::open_existing_for(store.clone(), "wf-future");
        assert!(
            matches!(
                opened,
                Err(MachineError::UnsupportedSchema { found, supported })
                    if found == SCHEMA_VERSION + 5 && supported == SCHEMA_VERSION
            ),
            "a future-version state must fail closed with UnsupportedSchema before typed parse"
        );
        assert!(matches!(
            WorkflowMachine::open_or_create(store, "wf-future", "p", "b", 1),
            Err(MachineError::UnsupportedSchema { .. })
        ));
    }

    #[test]
    fn live_v1_state_without_pending_overview_field_still_loads() {
        // BLOCKING-1 additive-field guard: an existing schema_version=1 state file that PREDATES
        // pending_overview (so the field is absent) must still deserialize — to None.
        let store = temp_store();
        let raw = format!(
            r#"{{"schema_version":{SCHEMA_VERSION},"workflow_id":"wf1","approval_epoch":0,"plan_revision":"p","baseline_commit":"b","total_stages":1,"expected_parent":"b","attempt_parent":"b","next_attempt":1,"phase":{{"phase":"draft"}}}}"#
        );
        store
            .write_state(
                "wf1",
                &serde_json::from_str::<serde_json::Value>(&raw).unwrap(),
            )
            .unwrap();
        let loaded = WorkflowMachine::open_existing_for(store, "wf1").unwrap();
        assert_eq!(loaded.snapshot().phase, Phase::Draft);
        assert_eq!(loaded.snapshot().pending_overview, None);
    }

    #[test]
    fn overview_verdict_is_bound_to_the_pending_overview_task() {
        // BLOCKING-1: begin_overview sets the single-active pending marker; the verdict must name
        // THAT task. A second begin_overview is rejected (single-active); a wrong-task verdict is
        // rejected; the correct-task verdict clears the marker and advances the gate.
        let m = machine(1);
        m.record_plan_review(Verdict::Ship, "review").unwrap(); // -> PlanReviewShip
        m.begin_overview(OverviewPhase::PreExec, "ov-1", "wf1", 0, "plan-r1", "base0")
            .unwrap();
        assert_eq!(
            m.snapshot().pending_overview,
            Some(PendingOverview {
                phase: OverviewPhase::PreExec,
                task_id: "ov-1".to_string()
            })
        );
        // Single-active: a second begin_overview while one is pending is rejected.
        assert!(matches!(
            m.begin_overview(OverviewPhase::PreExec, "ov-2", "wf1", 0, "plan-r1", "base0"),
            Err(MachineError::BindingMismatch(_))
        ));
        // A verdict naming the WRONG task is rejected (pending mismatch), gate not advanced.
        assert!(matches!(
            m.record_preexec_overview_for_task("ov-wrong", Verdict::Ship, "t"),
            Err(MachineError::BindingMismatch(_))
        ));
        assert_eq!(m.snapshot().phase, Phase::PlanReviewShip);
        assert!(m.snapshot().pending_overview.is_some());
        // The correct task advances the gate and clears the marker.
        m.record_preexec_overview_for_task("ov-1", Verdict::Ship, "t")
            .unwrap();
        assert_eq!(m.snapshot().phase, Phase::PreexecOverviewShip);
        assert_eq!(m.snapshot().pending_overview, None);
    }

    #[test]
    fn begin_overview_requires_the_matching_gate_phase() {
        // BLOCKING-1: a pre-exec overview is only legal at PlanReviewShip; a post-exec overview at
        // ReadyForPostexec. Phase mismatch is rejected.
        let m = machine(1);
        // At Draft, neither overview kind is legal.
        assert!(matches!(
            m.begin_overview(OverviewPhase::PreExec, "ov", "wf1", 0, "plan-r1", "base0"),
            Err(MachineError::WrongPhase(_))
        ));
        m.record_plan_review(Verdict::Ship, "review").unwrap(); // PlanReviewShip
                                                                // Post-exec at PlanReviewShip is the wrong gate.
        assert!(matches!(
            m.begin_overview(OverviewPhase::PostExec, "ov", "wf1", 0, "plan-r1", "base0"),
            Err(MachineError::WrongPhase(_))
        ));
        // Pre-exec is correct here.
        m.begin_overview(OverviewPhase::PreExec, "ov", "wf1", 0, "plan-r1", "base0")
            .unwrap();
    }

    #[test]
    fn rollback_unspawned_overview_clears_only_the_named_pending_marker() {
        // BLOCKING-1 rollback: an accept that set pending_overview then failed to reserve/create the
        // task can be rolled back, clearing the marker (so single-active is not wedged).
        let m = machine(1);
        m.record_plan_review(Verdict::Ship, "review").unwrap();
        m.begin_overview(OverviewPhase::PreExec, "ov-1", "wf1", 0, "plan-r1", "base0")
            .unwrap();
        // A rollback naming a DIFFERENT task is refused (does not clear the real marker).
        assert!(matches!(
            m.rollback_unspawned_overview("other", "x"),
            Err(MachineError::WrongPhase(_))
        ));
        assert!(m.snapshot().pending_overview.is_some());
        // The matching rollback clears it, so a fresh overview can begin again.
        m.rollback_unspawned_overview("ov-1", "reserve failed")
            .unwrap();
        assert_eq!(m.snapshot().pending_overview, None);
        m.begin_overview(OverviewPhase::PreExec, "ov-2", "wf1", 0, "plan-r1", "base0")
            .unwrap();
    }
}
