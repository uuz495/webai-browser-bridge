//! Log-injection guard for metadata-only audit lines.
//!
//! `gate` is the single home for security-sensitive decisions, so the audit-line sanitizer lives
//! here and is shared by every component that appends to an owner-readable audit log (the executor's
//! `webai-ask` audit, and the core daemon's submit/terminal audit).
//!
//! IMPORTANT: this is a LOG-INJECTION guard, NOT secret redaction. It strips control characters and
//! ALL whitespace so a hostile field value cannot inject a newline or terminal escape into a log
//! line, maps an empty result to `-`, and truncates to 128 chars. It does not attempt to detect or
//! remove secrets — callers are responsible for never passing secret-bearing content as a field.

/// Strip control characters / whitespace from an audit field so a hostile field value
/// cannot inject newlines or terminal escapes into the log.
pub fn sanitize_field(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .filter(|c| !c.is_control() && !c.is_whitespace())
        .collect();
    if cleaned.is_empty() {
        "-".to_string()
    } else {
        cleaned.chars().take(128).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_field_strips_control_and_whitespace() {
        assert_eq!(sanitize_field("10.101.34.242"), "10.101.34.242");
        assert_eq!(
            sanitize_field("bad\nvalue\twith spaces"),
            "badvaluewithspaces"
        );
        assert_eq!(sanitize_field(""), "-");
        assert_eq!(sanitize_field("   "), "-");
    }
}
