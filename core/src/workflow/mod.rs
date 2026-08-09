//! S4 workflow enforcement: versioned receipt chain + durable store (this chunk),
//! followed by the lease-claim binding, state machine, safe git, and dispatch
//! adapters in later chunks.
//!
//! ## D8 honesty (HARD constraint across the whole module)
//! S4 ships the **option-0** cooperative trust domain: the lease/receipt machinery
//! closes the *anonymous* submission bypass, prevents *accidental* workflow
//! shortcuts, and gives the honest daemon a protocol to enforce plus a
//! daemon-authored cooperative audit trail. It is **not** security enforcement
//! against a malicious same-uid process (which can read the 0600 signing key and
//! forge/delete receipts, jtis, and logs). No type, field, doc, or error in this
//! module may claim cryptographic enforcement, tamper-proof audit, unforgeable
//! approval, or non-repudiable history against a same-uid agent. True
//! non-mintability is a separate, deferred trust domain (see
//! `.webai/designs/s4-issuer-trust-domain.md`).

pub mod dispatch;
pub mod git;
pub mod machine;
pub mod orchestrate;
pub mod receipt;
pub mod registry;
pub mod store;
pub mod verifier;

pub use dispatch::{
    verify_dispatch_receipt, DispatchError, DispatchOverviewPhase, DispatchReceipt,
    DispatchTransition, ExpectedDispatch, RequiredValidation, ValidationRecord,
    DISPATCH_SCHEMA_VERSION,
};
pub use git::{GitError, GitIdentity, PushPolicy, SafeRepo};
pub use machine::{MachineError, Phase, WorkflowMachine, WorkflowRecord};
pub use orchestrate::{bound_lease_request, OrchestrateError};
pub use receipt::{
    canonical_bytes, content_hash, hex_sha256, is_safe_path_component, tuple_receipt_stem,
    AuthorizationTuple, LogEntry, Receipt, ReceiptKind, Verdict, GENESIS_PREV_HASH, SCHEMA_VERSION,
};
pub use registry::WorkflowRegistry;
pub use store::{PutOutcome, RecoveryScan, StoreError, WorkflowStore, MAX_LOG_DETAIL_BYTES};
pub use verifier::WorkflowLeaseVerifier;
