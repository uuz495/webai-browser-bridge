//! Phase 0f — Gate E: docs-contract grep tests (Pro projectreview3 finding #6 + #9).
//!
//! These assert that the SECURITY documentation matches code reality, so a future edit cannot
//! silently reintroduce a stale "loopback is trusted / relay sends no token / unauthenticated
//! curl" claim that would mislead an operator or adapter author. They read the repo's real
//! `docs/architecture.md` + top-level `README.md` and fail CLOSED if either:
//!
//! - drops the credentialed-relay model it must describe (service bearer + per-task capability + stripped client/forwarded identity), or
//! - reintroduces a known-stale trust phrase, or
//! - ships a `curl` example that hits `/v1/tasks` with NO authorization header.
//!
//! This is an integration test at the docs↔code boundary: it is the only gate that can catch a
//! security doc drifting away from the enforced HTTP contract.

use std::path::{Path, PathBuf};

fn repo_doc(rel: &str) -> PathBuf {
    // CARGO_MANIFEST_DIR is .../webai-dispatch/core; the docs live one level up.
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(rel)
}

fn read(rel: &str) -> String {
    let path = repo_doc(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// Extract the contents of every fenced ``` code block (the fence lines themselves excluded).
fn code_blocks(md: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut in_block = false;
    let mut cur = String::new();
    for line in md.lines() {
        if line.trim_start().starts_with("```") {
            if in_block {
                blocks.push(std::mem::take(&mut cur));
            }
            in_block = !in_block;
        } else if in_block {
            cur.push_str(line);
            cur.push('\n');
        }
    }
    blocks
}

/// Stale claims that finding #6 called out as removed. None may reappear in a security doc.
const STALE_TRUST_PHRASES: &[&str] = &[
    "trusts the caller",
    "auth-bypass",
    "no default headers",
    "trusts loopback",
    "unauthenticated curl",
];

#[test]
fn architecture_describes_the_credentialed_relay_and_has_no_stale_trust_claim() {
    let arch = read("docs/architecture.md");
    let lower = arch.to_lowercase();

    // POSITIVE: the trust model is the credentialed relay, not "loopback is trusted".
    assert!(
        lower.contains("service-token") || lower.contains("service bearer"),
        "architecture.md must describe the gateway's service credential to core"
    );
    assert!(
        lower.contains("x-webai-task-capability"),
        "architecture.md must describe the per-task capability"
    );
    assert!(
        lower.contains("never forwards the client")
            || (lower.contains("stripped") && lower.contains("forwarded")),
        "architecture.md must state client/forwarded identity headers are not forwarded/are stripped"
    );

    // NEGATIVE: no stale trust phrasing.
    for phrase in STALE_TRUST_PHRASES {
        assert!(
            !lower.contains(phrase),
            "architecture.md still contains stale trust phrase {phrase:?} (finding #6)"
        );
    }
}

#[test]
fn readme_describes_credentialed_api_and_ships_no_unauthenticated_curl() {
    let readme = read("README.md");
    let lower = readme.to_lowercase();

    // POSITIVE: the API section names the real credentials.
    assert!(
        lower.contains("service bearer") || lower.contains("service token"),
        "README.md must say submit requires the daemon service bearer"
    );
    assert!(
        lower.contains("x-webai-task-capability"),
        "README.md must document the per-task capability header"
    );
    assert!(
        lower.contains("operator bearer"),
        "README.md must document the operator bearer for operator routes"
    );

    // NEGATIVE: no stale trust phrasing.
    for phrase in STALE_TRUST_PHRASES {
        assert!(
            !lower.contains(phrase),
            "README.md still contains stale trust phrase {phrase:?} (finding #6)"
        );
    }

    // NEGATIVE: every curl/code example that hits /v1/tasks MUST carry an auth header — there is no
    // "anonymous curl POST /v1/tasks" example anymore (finding #6's specific regression).
    let blocks = code_blocks(&readme);
    let task_blocks: Vec<&String> = blocks.iter().filter(|b| b.contains("/v1/tasks")).collect();
    assert!(
        !task_blocks.is_empty(),
        "README.md should show at least one /v1/tasks example (sanity: the grep target exists)"
    );
    for block in task_blocks {
        let b = block.to_lowercase();
        assert!(
            b.contains("authorization") || b.contains("x-webai-task-capability"),
            "a README /v1/tasks example carries no auth header (stale no-auth example):\n{block}"
        );
    }
}
