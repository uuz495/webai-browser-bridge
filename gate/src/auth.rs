use std::sync::Arc;

#[derive(Clone, Default)]
pub struct ServiceCredential(Option<Arc<str>>);

impl ServiceCredential {
    pub fn new(token: Option<Arc<str>>) -> Self {
        Self(non_empty_token(token))
    }

    #[allow(dead_code)] // used by a later chunk's diagnostics; covered by unit test now
    pub fn is_configured(&self) -> bool {
        self.0.is_some()
    }

    pub fn matches_bearer(&self, authorization: Option<&str>) -> bool {
        bearer_matches(self.0.as_deref(), authorization)
    }
}

impl From<Option<Arc<str>>> for ServiceCredential {
    fn from(token: Option<Arc<str>>) -> Self {
        Self::new(token)
    }
}

#[derive(Clone, Default)]
pub struct OperatorCredential(Option<Arc<str>>);

impl OperatorCredential {
    pub fn new(token: Option<Arc<str>>) -> Self {
        Self(non_empty_token(token))
    }

    pub fn is_configured(&self) -> bool {
        self.0.is_some()
    }

    pub fn matches_bearer(&self, authorization: Option<&str>) -> bool {
        bearer_matches(self.0.as_deref(), authorization)
    }
}

impl From<Option<Arc<str>>> for OperatorCredential {
    fn from(token: Option<Arc<str>>) -> Self {
        Self::new(token)
    }
}

pub mod wire {
    pub const CONNECTOR_INTERMEDIATE_AUDIENCE: &str = "webai:connector-intermediate:v1";
    pub const HEADER_CONNECTOR_INTERMEDIATE_CAPABILITY: &str =
        "x-webai-connector-intermediate-capability";
    pub const HEADER_IDEMPOTENCY_KEY: &str = "x-webai-idempotency-key";
    pub const HEADER_TASK_CAPABILITY: &str = "x-webai-task-capability";
    pub const HEADER_WORKFLOW_LEASE: &str = "x-webai-workflow-lease";
}

fn non_empty_token(token: Option<Arc<str>>) -> Option<Arc<str>> {
    token.filter(|value| !value.is_empty())
}

fn bearer_matches(expected: Option<&str>, authorization: Option<&str>) -> bool {
    let (Some(expected), Some(candidate)) = (expected, authorization.and_then(parse_bearer_header))
    else {
        return false;
    };

    constant_time_eq(candidate.as_bytes(), expected.as_bytes())
}

fn parse_bearer_header(value: &str) -> Option<&str> {
    let token = value.strip_prefix("Bearer ")?;
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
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

#[cfg(test)]
mod tests {
    use super::{parse_bearer_header, OperatorCredential, ServiceCredential};
    use std::sync::Arc;

    #[test]
    fn bearer_parser_accepts_only_the_expected_scheme_and_value() {
        assert_eq!(
            parse_bearer_header("Bearer secret-token"),
            Some("secret-token")
        );
        assert_eq!(parse_bearer_header("Basic secret-token"), None);
        assert_eq!(parse_bearer_header("bearer secret-token"), None);
        assert_eq!(parse_bearer_header("Bearer"), None);
        assert_eq!(parse_bearer_header("Bearer "), None);
    }

    #[test]
    fn service_credential_matches_in_constant_time_shape() {
        let credential = ServiceCredential::new(Some(Arc::<str>::from("secret-token")));

        assert!(credential.is_configured());
        assert!(credential.matches_bearer(Some("Bearer secret-token")));
        assert!(!credential.matches_bearer(Some("Bearer secret-tokem")));
        assert!(!credential.matches_bearer(Some("Bearer secret-token-extra")));
        assert!(!credential.matches_bearer(None));
        assert!(!credential.matches_bearer(Some("Basic secret-token")));
    }

    #[test]
    fn operator_credential_fails_closed_when_missing_or_empty() {
        let missing = OperatorCredential::new(None);
        let empty = OperatorCredential::new(Some(Arc::<str>::from("")));

        assert!(!missing.is_configured());
        assert!(!empty.is_configured());
        assert!(!missing.matches_bearer(Some("Bearer secret-token")));
        assert!(!empty.matches_bearer(Some("Bearer ")));
    }

    #[test]
    fn operator_credential_matches_and_rejects_malformed_headers() {
        let credential = OperatorCredential::new(Some(Arc::<str>::from("operator-token")));

        assert!(credential.matches_bearer(Some("Bearer operator-token")));
        assert!(!credential.matches_bearer(Some("bearer operator-token")));
        assert!(!credential.matches_bearer(Some("Bearer")));
        assert!(!credential.matches_bearer(Some("Bearer wrong-token")));
    }
}
