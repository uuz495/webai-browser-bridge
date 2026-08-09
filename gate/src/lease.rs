use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use hmac::{Hmac, Mac};
use rand::{rngs::OsRng, RngCore};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::Sha256;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CAPABILITY_TYPE: &str = "cap";
const LEASE_TYPE: &str = "lease";
const LEASE_AUDIENCE: &str = "webai-dispatch";

/// Issuer/key id carried in the lease (S4 design delta 9). Under option-0 there is a
/// single same-uid HMAC key, so this is a constant; it exists so a future separate
/// trust domain (separate-uid issuer / rotated keys) can be distinguished without a
/// wire-format break. It is NOT a security boundary on its own (D8).
pub const DEFAULT_KEY_ID: &str = "default";

type HmacSha256 = Hmac<Sha256>;

/// The current API/provider wire representation for intent.
///
/// `None` preserves the existing runner behavior and means `implement`. Unknown
/// strings are rejected instead of being downgraded to a lease-free intent.
pub type Intent = Option<String>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityClaims {
    pub typ: String,
    pub task_id: String,
    pub iat: u64,
    pub exp: u64,
}

pub struct TaskCapability;

impl TaskCapability {
    pub fn mint(key: &[u8], task_id: &str, ttl: Duration) -> String {
        Self::mint_at(key, task_id, ttl, unix_now())
    }

    pub fn verify(
        key: &[u8],
        token: &str,
        expected_task_id: &str,
        now: u64,
    ) -> Result<(), CapabilityError> {
        let claims: CapabilityClaims =
            verify_claims(key, token).map_err(CapabilityError::from_token_error)?;

        if claims.typ != CAPABILITY_TYPE {
            return Err(CapabilityError::WrongType);
        }
        if claims.task_id != expected_task_id {
            return Err(CapabilityError::WrongTask);
        }
        // Check audience before expiry so an Expired result still proves that the MAC-valid token
        // belongs to this exact task. Core may then consult the task's persisted lifecycle to cover
        // an unbounded queue wait without accepting an expired capability for another task.
        if now >= claims.exp {
            return Err(CapabilityError::Expired);
        }

        Ok(())
    }

    fn mint_at(key: &[u8], task_id: &str, ttl: Duration, now: u64) -> String {
        let claims = CapabilityClaims {
            typ: CAPABILITY_TYPE.to_string(),
            task_id: task_id.to_string(),
            iat: now,
            exp: now.saturating_add(ttl.as_secs()),
        };
        sign_claims(key, &claims)
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CapabilityError {
    #[error("malformed task capability")]
    Malformed,
    #[error("invalid task capability MAC")]
    InvalidMac,
    #[error("invalid task capability claims")]
    InvalidClaims,
    #[error("wrong task capability type")]
    WrongType,
    #[error("task capability expired")]
    Expired,
    #[error("task capability is for a different task")]
    WrongTask,
}

impl CapabilityError {
    fn from_token_error(error: TokenError) -> Self {
        match error {
            TokenError::Malformed => Self::Malformed,
            TokenError::InvalidMac => Self::InvalidMac,
            TokenError::InvalidClaims => Self::InvalidClaims,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverviewPhase {
    PreExec,
    PostExec,
}

/// Transition-specific lease binding (S4 design delta 9). The fields common to every
/// transition (workflow_id / approval_epoch / plan_revision / baseline_commit) live
/// on [`LeaseClaims`]; each variant adds only what is specific to that transition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LeaseTransition {
    PlanReview {
        /// The plan-review task this lease authorizes. The daemon accept boundary binds
        /// this to the submitted `workflow_task_id`, just like implementation tasks.
        task_id: String,
    },
    Implement {
        /// 1-based stage index this implement targets.
        stage_id: u32,
        /// 1-based attempt index within the stage (delta 5: FIX-FIRST attempts).
        attempt_id: u32,
        /// The commit this stage must start from: the approved baseline for stage 1
        /// (delta 4) or the previous passing stage's result commit for stage n>1.
        expected_parent: String,
        /// The implementation task this lease authorizes (F2.2 / delta 9). The daemon's
        /// accept boundary binds `task_id == the submitted task id` under the workflow
        /// lock (S6 wiring) + durably reserves it, so a lease for one stage/attempt can
        /// only launch its own task. A context-free CLI mint leaves this empty, which the
        /// production verifier rejects.
        task_id: String,
        /// Receipt stems that must already exist for this transition to be authorized.
        required_receipts: Vec<String>,
    },
    Review {
        /// The stage whose implementation is under review.
        stage_id: u32,
        /// The implementation task being reviewed (delta 9).
        impl_task_id: String,
        /// The commit produced by that implementation, under review (delta 9).
        result_commit: String,
        /// The review task this lease authorizes. The daemon accept boundary binds
        /// this to the submitted `workflow_task_id`.
        task_id: String,
    },
    Overview {
        phase: OverviewPhase,
        /// The phase-appropriate commit: baseline for pre-exec, final for post-exec (delta 9).
        commit: String,
        /// The overview task this lease authorizes (Phase 0c item 3). Like PlanReview/Review,
        /// the daemon accept boundary binds this to the submitted `workflow_task_id` and
        /// durably reserves it, so an overview run is a tracked, single-use task. A context-free
        /// CLI mint leaves this empty, which the production verifier rejects (non-empty required).
        task_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseClaims {
    pub typ: String,
    pub jti: String,
    pub aud: String,
    /// Issuer/key id (delta 9). Constant under option-0; present for forward-compat.
    pub key_id: String,
    /// Common workflow binding (delta 2): every lease names the workflow + epoch +
    /// the approved plan revision + baseline it is authorized against.
    pub workflow_id: String,
    pub approval_epoch: u64,
    pub plan_revision: String,
    pub baseline_commit: String,
    pub transition: LeaseTransition,
    pub iat: u64,
    /// Not-before (delta 9): a lease minted with a future `nbf` is not yet valid.
    pub nbf: u64,
    pub exp: u64,
}

/// Everything needed to mint a lease except the time-bounds (iat/nbf/exp) and jti,
/// which the minter fills. Keeps the common workflow binding and the transition
/// specifics together so mint sites cannot forget a binding field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseRequest {
    pub workflow_id: String,
    pub approval_epoch: u64,
    pub plan_revision: String,
    pub baseline_commit: String,
    pub transition: LeaseTransition,
}

pub struct Lease;

impl Lease {
    pub(crate) fn mint(key: &[u8], claims: &LeaseClaims) -> String {
        sign_claims(key, claims)
    }
}

/// Same-uid honest minter (D8): the launcher/executor reads the 0600 signing key and mints a
/// single-use workflow lease bound to `request`. Bar-raising + audit, NOT crypto
/// non-mintability. The daemon consumes it once at submit (`LeaseVerifier::verify`).
pub fn mint_lease(key: &[u8], request: LeaseRequest, ttl: Duration) -> String {
    mint_lease_at(key, request, ttl, unix_now())
}

fn mint_lease_at(key: &[u8], request: LeaseRequest, ttl: Duration, now: u64) -> String {
    let claims = LeaseClaims {
        typ: LEASE_TYPE.to_string(),
        jti: random_hex(16),
        aud: LEASE_AUDIENCE.to_string(),
        key_id: DEFAULT_KEY_ID.to_string(),
        workflow_id: request.workflow_id,
        approval_epoch: request.approval_epoch,
        plan_revision: request.plan_revision,
        baseline_commit: request.baseline_commit,
        transition: request.transition,
        iat: now,
        nbf: now,
        exp: now.saturating_add(ttl.as_secs()),
    };
    Lease::mint(key, &claims)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedLease {
    pub claims: LeaseClaims,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LeaseError {
    #[error("malformed workflow lease")]
    Malformed,
    #[error("invalid workflow lease MAC")]
    InvalidMac,
    #[error("invalid workflow lease claims")]
    InvalidClaims,
    #[error("wrong workflow lease type")]
    WrongType,
    #[error("wrong workflow lease audience")]
    WrongAudience,
    #[error("unknown workflow lease key id")]
    WrongKeyId,
    #[error("workflow lease is not yet valid")]
    NotYetValid,
    #[error("workflow lease expired")]
    Expired,
    #[error("workflow lease was already consumed")]
    Replayed,
    #[error("unknown intent {0:?}")]
    UnknownIntent(String),
    #[error("workflow lease transition does not match intent")]
    TransitionMismatch,
    /// The lease's workflow binding does not match the daemon's current authorized
    /// state (S4 production verifier). Carries a short reason for tests/diagnostics; the
    /// daemon collapses every lease error to one opaque 403.
    #[error("workflow lease binding mismatch: {0}")]
    BindingMismatch(String),
}

impl LeaseError {
    fn from_token_error(error: TokenError) -> Self {
        match error {
            TokenError::Malformed => Self::Malformed,
            TokenError::InvalidMac => Self::InvalidMac,
            TokenError::InvalidClaims => Self::InvalidClaims,
        }
    }
}

pub trait LeaseVerifier: Send + Sync {
    fn verify(&self, token: &str, intent: &Intent, now: u64) -> Result<VerifiedLease, LeaseError>;
}

/// In-memory consumed-jti set. NOTE: this does NOT survive a daemon restart; the S4
/// production verifier additionally records consumed jtis in the durable
/// `core::workflow::WorkflowStore` to close the cross-restart replay window (delta 7).
#[derive(Debug, Default)]
pub struct ConsumedLeases {
    consumed: Mutex<HashSet<String>>,
}

impl ConsumedLeases {
    pub fn check_and_consume(&self, jti: &str) -> bool {
        self.consumed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(jti.to_string())
    }
}

#[derive(Clone)]
pub struct TestLeaseIssuer {
    key: Arc<[u8]>,
    consumed: Arc<ConsumedLeases>,
}

impl TestLeaseIssuer {
    pub fn new(key: Arc<[u8]>) -> Self {
        Self {
            key,
            consumed: Arc::new(ConsumedLeases::default()),
        }
    }

    pub fn issue(&self, request: LeaseRequest, ttl: Duration) -> String {
        self.issue_at(request, ttl, unix_now())
    }

    fn issue_at(&self, request: LeaseRequest, ttl: Duration, now: u64) -> String {
        // Single claim-construction path: the daemon test seam and the executor-facing
        // `mint_lease` build identical claims (jti/aud/typ), guaranteeing wire-compat.
        mint_lease_at(&self.key, request, ttl, now)
    }
}

/// Verify a lease token's cryptography + structural claims (MAC, type, audience,
/// non-empty jti, nbf/exp) WITHOUT consuming the jti or matching the intent. Both the
/// in-memory [`TestLeaseIssuer`] and the daemon's durable production verifier build on
/// this so the crypto path is shared. The caller layers intent-match, the durable
/// single-use check, and any receipt-chain binding on top.
pub fn verify_lease_token(key: &[u8], token: &str, now: u64) -> Result<LeaseClaims, LeaseError> {
    let claims: LeaseClaims = verify_claims(key, token).map_err(LeaseError::from_token_error)?;

    if claims.typ != LEASE_TYPE {
        return Err(LeaseError::WrongType);
    }
    if claims.aud != LEASE_AUDIENCE {
        return Err(LeaseError::WrongAudience);
    }
    // Reject an unknown issuer/key id now, even though only DEFAULT_KEY_ID exists under
    // option-0 — so a future separate trust domain can't be impersonated by an old key.
    if claims.key_id != DEFAULT_KEY_ID {
        return Err(LeaseError::WrongKeyId);
    }
    if claims.jti.is_empty() {
        return Err(LeaseError::InvalidClaims);
    }
    if now < claims.nbf {
        return Err(LeaseError::NotYetValid);
    }
    if now >= claims.exp {
        return Err(LeaseError::Expired);
    }
    Ok(claims)
}

/// Layer intent-match onto verified claims. Shared by every verifier so a lease minted
/// for one transition can never satisfy a different intent.
pub fn check_intent_matches(claims: &LeaseClaims, intent: &Intent) -> Result<(), LeaseError> {
    let parsed_intent = ParsedIntent::parse(intent)?;
    if parsed_intent.matches(&claims.transition) {
        Ok(())
    } else {
        Err(LeaseError::TransitionMismatch)
    }
}

impl LeaseVerifier for TestLeaseIssuer {
    fn verify(&self, token: &str, intent: &Intent, now: u64) -> Result<VerifiedLease, LeaseError> {
        let claims = verify_lease_token(&self.key, token, now)?;
        check_intent_matches(&claims, intent)?;
        if !self.consumed.check_and_consume(&claims.jti) {
            return Err(LeaseError::Replayed);
        }
        Ok(VerifiedLease { claims })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParsedIntent {
    Implement,
    Review,
    Overview,
    Ask,
    Investigate,
}

impl ParsedIntent {
    pub fn parse(intent: &Intent) -> Result<Self, LeaseError> {
        match intent.as_deref() {
            None | Some("implement") => Ok(Self::Implement),
            Some("review") => Ok(Self::Review),
            Some("overview") => Ok(Self::Overview),
            Some("ask") => Ok(Self::Ask),
            Some("investigate") => Ok(Self::Investigate),
            Some(other) => Err(LeaseError::UnknownIntent(other.to_string())),
        }
    }

    /// Only implementation changes participate in workflow enforcement. Review,
    /// overview, ask, and investigate are read-only turns and use service auth only.
    pub fn requires_lease(self) -> bool {
        matches!(self, Self::Implement)
    }

    fn matches(self, transition: &LeaseTransition) -> bool {
        matches!(
            (self, transition),
            (Self::Implement, LeaseTransition::Implement { .. })
                | (Self::Review, LeaseTransition::Review { .. })
                | (Self::Review, LeaseTransition::PlanReview { .. })
                | (Self::Overview, LeaseTransition::Overview { .. })
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenError {
    Malformed,
    InvalidMac,
    InvalidClaims,
}

fn sign_claims<T: Serialize>(key: &[u8], claims: &T) -> String {
    let json = serde_json::to_vec(claims).expect("serializing token claims cannot fail");
    let signed = URL_SAFE_NO_PAD.encode(json);
    let mac = hmac_sha256(key, signed.as_bytes());
    format!("{signed}.{}", URL_SAFE_NO_PAD.encode(mac))
}

fn verify_claims<T: DeserializeOwned>(key: &[u8], token: &str) -> Result<T, TokenError> {
    let (signed, encoded_mac) = split_token(token)?;
    let supplied_mac = URL_SAFE_NO_PAD
        .decode(encoded_mac)
        .map_err(|_| TokenError::InvalidMac)?;
    let expected_mac = hmac_sha256(key, signed.as_bytes());

    if !constant_time_eq(&supplied_mac, &expected_mac) {
        return Err(TokenError::InvalidMac);
    }

    let json = URL_SAFE_NO_PAD
        .decode(signed)
        .map_err(|_| TokenError::InvalidClaims)?;
    serde_json::from_slice(&json).map_err(|_| TokenError::InvalidClaims)
}

fn split_token(token: &str) -> Result<(&str, &str), TokenError> {
    let mut parts = token.split('.');
    let Some(signed) = parts.next() else {
        return Err(TokenError::Malformed);
    };
    let Some(encoded_mac) = parts.next() else {
        return Err(TokenError::Malformed);
    };
    if signed.is_empty() || encoded_mac.is_empty() || parts.next().is_some() {
        return Err(TokenError::Malformed);
    }
    Ok((signed, encoded_mac))
}

fn hmac_sha256(key: &[u8], input: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts keys of any length");
    mac.update(input);
    let bytes = mac.finalize().into_bytes();
    let mut output = [0_u8; 32];
    output.copy_from_slice(&bytes);
    output
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let max_len = left.len().max(right.len());
    let mut diff = left.len() ^ right.len();

    for index in 0..max_len {
        let left_byte = if index < left.len() { left[index] } else { 0 };
        let right_byte = if index < right.len() { right[index] } else { 0 };
        diff |= usize::from(left_byte ^ right_byte);
    }

    diff == 0
}

fn random_hex(byte_len: usize) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut bytes = vec![0_u8; byte_len];
    let mut rng = OsRng;
    rng.fill_bytes(&mut bytes);

    let mut output = String::with_capacity(byte_len.saturating_mul(2));
    for byte in bytes {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_700_000_000;

    fn key() -> Arc<[u8]> {
        Arc::<[u8]>::from(vec![0x5a; 32])
    }

    fn implement_request() -> LeaseRequest {
        LeaseRequest {
            workflow_id: "wf1".to_string(),
            approval_epoch: 0,
            plan_revision: "plan-r1".to_string(),
            baseline_commit: "abc123".to_string(),
            transition: LeaseTransition::Implement {
                stage_id: 1,
                attempt_id: 1,
                expected_parent: "abc123".to_string(),
                task_id: "task-impl".to_string(),
                required_receipts: vec!["plan-accepted".to_string()],
            },
        }
    }

    fn review_request() -> LeaseRequest {
        LeaseRequest {
            workflow_id: "wf1".to_string(),
            approval_epoch: 0,
            plan_revision: "plan-r1".to_string(),
            baseline_commit: "abc123".to_string(),
            transition: LeaseTransition::Review {
                stage_id: 1,
                impl_task_id: "task-impl".to_string(),
                result_commit: "def456".to_string(),
                task_id: "task-review".to_string(),
            },
        }
    }

    fn alter_mac(token: &str) -> String {
        let mut altered = token.as_bytes().to_vec();
        let mac_index = token.find('.').expect("token separator") + 1;
        altered[mac_index] = if altered[mac_index] == b'A' {
            b'B'
        } else {
            b'A'
        };
        String::from_utf8(altered).expect("base64url token is utf-8")
    }

    #[test]
    fn task_capability_accepts_a_valid_token() {
        let token = TaskCapability::mint_at(&key(), "task-a", Duration::from_secs(60), NOW);

        assert_eq!(
            TaskCapability::verify(&key(), &token, "task-a", NOW + 1),
            Ok(())
        );
    }

    #[test]
    fn task_capability_rejects_an_altered_mac_before_claims_are_used() {
        let token = TaskCapability::mint_at(&key(), "task-a", Duration::from_secs(60), NOW);
        let forged = alter_mac(&token);

        assert_eq!(
            TaskCapability::verify(&key(), &forged, "task-a", NOW + 1),
            Err(CapabilityError::InvalidMac)
        );
    }

    #[test]
    fn token_claims_are_not_parsed_before_the_mac_check() {
        assert_eq!(
            TaskCapability::verify(&key(), "not-base64.AA", "task-a", NOW + 1),
            Err(CapabilityError::InvalidMac)
        );
    }

    #[test]
    fn task_capability_rejects_expiry() {
        let token = TaskCapability::mint_at(&key(), "task-a", Duration::from_secs(10), NOW);

        assert_eq!(
            TaskCapability::verify(&key(), &token, "task-a", NOW + 10),
            Err(CapabilityError::Expired)
        );
    }

    #[test]
    fn task_capability_is_bound_to_its_task_audience() {
        let token = TaskCapability::mint_at(&key(), "task-a", Duration::from_secs(60), NOW);

        assert_eq!(
            TaskCapability::verify(&key(), &token, "task-b", NOW + 1),
            Err(CapabilityError::WrongTask)
        );
    }

    #[test]
    fn expired_task_capability_still_rejects_the_wrong_audience_first() {
        let token = TaskCapability::mint_at(&key(), "task-a", Duration::from_secs(10), NOW);

        assert_eq!(
            TaskCapability::verify(&key(), &token, "task-b", NOW + 10),
            Err(CapabilityError::WrongTask)
        );
    }

    #[test]
    fn task_capability_rejects_the_wrong_token_type() {
        let claims = CapabilityClaims {
            typ: LEASE_TYPE.to_string(),
            task_id: "task-a".to_string(),
            iat: NOW,
            exp: NOW + 60,
        };
        let token = sign_claims(&key(), &claims);

        assert_eq!(
            TaskCapability::verify(&key(), &token, "task-a", NOW + 1),
            Err(CapabilityError::WrongType)
        );
    }

    #[test]
    fn lease_accepts_a_valid_transition_and_round_trips_the_binding() {
        let issuer = TestLeaseIssuer::new(key());
        let token = issuer.issue_at(implement_request(), Duration::from_secs(60), NOW);
        let intent = Some("implement".to_string());

        let verified = issuer
            .verify(&token, &intent, NOW + 1)
            .expect("valid lease");
        assert_eq!(verified.claims.workflow_id, "wf1");
        assert_eq!(verified.claims.plan_revision, "plan-r1");
        assert_eq!(verified.claims.baseline_commit, "abc123");
        assert_eq!(verified.claims.key_id, DEFAULT_KEY_ID);
        assert_eq!(verified.claims.nbf, NOW);
        match verified.claims.transition {
            LeaseTransition::Implement {
                stage_id,
                attempt_id,
                expected_parent,
                task_id,
                required_receipts,
            } => {
                assert_eq!(stage_id, 1);
                assert_eq!(attempt_id, 1);
                assert_eq!(expected_parent, "abc123");
                assert_eq!(task_id, "task-impl");
                assert_eq!(required_receipts, vec!["plan-accepted".to_string()]);
            }
            other => panic!("unexpected transition {other:?}"),
        }
    }

    #[test]
    fn lease_rejects_an_altered_mac() {
        let issuer = TestLeaseIssuer::new(key());
        let token = issuer.issue_at(implement_request(), Duration::from_secs(60), NOW);
        let forged = alter_mac(&token);
        let intent = Some("implement".to_string());

        assert_eq!(
            issuer.verify(&forged, &intent, NOW + 1),
            Err(LeaseError::InvalidMac)
        );
    }

    #[test]
    fn lease_rejects_expiry() {
        let issuer = TestLeaseIssuer::new(key());
        let token = issuer.issue_at(implement_request(), Duration::from_secs(10), NOW);
        let intent = Some("implement".to_string());

        assert_eq!(
            issuer.verify(&token, &intent, NOW + 10),
            Err(LeaseError::Expired)
        );
    }

    #[test]
    fn lease_rejects_a_not_yet_valid_nbf() {
        // A lease minted "now" is not valid one second earlier (delta 9 nbf).
        let issuer = TestLeaseIssuer::new(key());
        let token = issuer.issue_at(implement_request(), Duration::from_secs(60), NOW);
        let intent = Some("implement".to_string());

        assert_eq!(
            issuer.verify(&token, &intent, NOW - 1),
            Err(LeaseError::NotYetValid)
        );
        // ...and a not-yet-valid rejection must not consume the lease.
        issuer
            .verify(&token, &intent, NOW + 1)
            .expect("valid once nbf has passed");
    }

    #[test]
    fn lease_is_single_use() {
        let issuer = TestLeaseIssuer::new(key());
        let token = issuer.issue_at(implement_request(), Duration::from_secs(60), NOW);
        let intent = Some("implement".to_string());

        issuer
            .verify(&token, &intent, NOW + 1)
            .expect("first lease use");
        assert_eq!(
            issuer.verify(&token, &intent, NOW + 2),
            Err(LeaseError::Replayed)
        );
    }

    #[test]
    fn lease_rejects_the_wrong_audience() {
        let issuer = TestLeaseIssuer::new(key());
        let claims = LeaseClaims {
            typ: LEASE_TYPE.to_string(),
            jti: "wrong-audience-jti".to_string(),
            aud: "some-other-service".to_string(),
            key_id: DEFAULT_KEY_ID.to_string(),
            workflow_id: "wf1".to_string(),
            approval_epoch: 0,
            plan_revision: "plan-r1".to_string(),
            baseline_commit: "abc123".to_string(),
            transition: implement_request().transition,
            iat: NOW,
            nbf: NOW,
            exp: NOW + 60,
        };
        let token = Lease::mint(&key(), &claims);
        let intent = Some("implement".to_string());

        assert_eq!(
            issuer.verify(&token, &intent, NOW + 1),
            Err(LeaseError::WrongAudience)
        );
    }

    #[test]
    fn lease_rejects_an_unknown_key_id() {
        // F2.5: a lease carrying a key_id other than DEFAULT_KEY_ID is rejected.
        let issuer = TestLeaseIssuer::new(key());
        let claims = LeaseClaims {
            typ: LEASE_TYPE.to_string(),
            jti: "wrong-key-id-jti".to_string(),
            aud: LEASE_AUDIENCE.to_string(),
            key_id: "some-other-issuer".to_string(),
            workflow_id: "wf1".to_string(),
            approval_epoch: 0,
            plan_revision: "plan-r1".to_string(),
            baseline_commit: "abc123".to_string(),
            transition: implement_request().transition,
            iat: NOW,
            nbf: NOW,
            exp: NOW + 60,
        };
        let token = Lease::mint(&key(), &claims);
        assert_eq!(
            issuer.verify(&token, &Some("implement".to_string()), NOW + 1),
            Err(LeaseError::WrongKeyId)
        );
    }

    #[test]
    fn lease_rejects_the_wrong_token_type() {
        let issuer = TestLeaseIssuer::new(key());
        let claims = LeaseClaims {
            typ: CAPABILITY_TYPE.to_string(),
            jti: "wrong-type-jti".to_string(),
            aud: LEASE_AUDIENCE.to_string(),
            key_id: DEFAULT_KEY_ID.to_string(),
            workflow_id: "wf1".to_string(),
            approval_epoch: 0,
            plan_revision: "plan-r1".to_string(),
            baseline_commit: "abc123".to_string(),
            transition: implement_request().transition,
            iat: NOW,
            nbf: NOW,
            exp: NOW + 60,
        };
        let token = Lease::mint(&key(), &claims);
        let intent = Some("implement".to_string());

        assert_eq!(
            issuer.verify(&token, &intent, NOW + 1),
            Err(LeaseError::WrongType)
        );
    }

    #[test]
    fn lease_transition_must_match_intent() {
        let issuer = TestLeaseIssuer::new(key());
        let token = issuer.issue_at(review_request(), Duration::from_secs(60), NOW);
        let implement = Some("implement".to_string());

        assert_eq!(
            issuer.verify(&token, &implement, NOW + 1),
            Err(LeaseError::TransitionMismatch)
        );

        let review = Some("review".to_string());
        issuer
            .verify(&token, &review, NOW + 1)
            .expect("a mismatch must not consume the lease");
    }

    #[test]
    fn missing_intent_defaults_to_implement() {
        let issuer = TestLeaseIssuer::new(key());
        let token = issuer.issue_at(implement_request(), Duration::from_secs(60), NOW);
        let missing: Intent = None;

        issuer
            .verify(&token, &missing, NOW + 1)
            .expect("missing intent uses the existing implement default");

        let review_token = issuer.issue_at(review_request(), Duration::from_secs(60), NOW);
        assert_eq!(
            issuer.verify(&review_token, &missing, NOW + 1),
            Err(LeaseError::TransitionMismatch)
        );
    }

    #[test]
    fn unknown_intent_is_rejected_without_consuming_the_lease() {
        let issuer = TestLeaseIssuer::new(key());
        let token = issuer.issue_at(implement_request(), Duration::from_secs(60), NOW);
        let unknown = Some("deploy".to_string());

        assert_eq!(
            issuer.verify(&token, &unknown, NOW + 1),
            Err(LeaseError::UnknownIntent("deploy".to_string()))
        );

        let implement = Some("implement".to_string());
        issuer
            .verify(&token, &implement, NOW + 1)
            .expect("unknown intent rejection must not consume the lease");
    }

    #[test]
    fn investigate_is_read_only_and_requires_no_workflow_lease() {
        let intent = Some("investigate".to_string());
        let parsed = ParsedIntent::parse(&intent).unwrap();
        assert_eq!(parsed, ParsedIntent::Investigate);
        assert!(!parsed.requires_lease());
    }

    #[test]
    fn consumed_lease_check_is_atomic() {
        use std::sync::Barrier;
        use std::thread;

        let consumed = Arc::new(ConsumedLeases::default());
        let barrier = Arc::new(Barrier::new(3));
        let mut handles = Vec::new();

        for _ in 0..2 {
            let consumed = consumed.clone();
            let barrier = barrier.clone();
            handles.push(thread::spawn(move || {
                barrier.wait();
                consumed.check_and_consume("shared-jti")
            }));
        }

        barrier.wait();
        let accepted = handles
            .into_iter()
            .map(|handle| handle.join().expect("consumer thread"))
            .filter(|accepted| *accepted)
            .count();
        assert_eq!(accepted, 1);
    }

    #[test]
    fn mint_lease_round_trips_through_the_verifier() {
        let key = key();
        let issuer = TestLeaseIssuer::new(key.clone());

        // The executor-facing `mint_lease_at` and the daemon test seam share one claim path,
        // so a minted lease verifies for the matching intent (Implement and Review).
        let implement = mint_lease_at(&key, implement_request(), Duration::from_secs(60), NOW);
        issuer
            .verify(&implement, &Some("implement".to_string()), NOW + 1)
            .expect("minted implement lease verifies");

        let review = mint_lease_at(&key, review_request(), Duration::from_secs(60), NOW);
        issuer
            .verify(&review, &Some("review".to_string()), NOW + 1)
            .expect("minted review lease verifies");

        // A lease minted for Implement is rejected when presented as a review intent.
        let mismatched = mint_lease_at(&key, implement_request(), Duration::from_secs(60), NOW);
        assert_eq!(
            issuer.verify(&mismatched, &Some("review".to_string()), NOW + 1),
            Err(LeaseError::TransitionMismatch)
        );
    }
}
