use std::collections::HashSet;

pub const COOKIE_HEADER_BUDGET: usize = 8000;

pub const COOKIE_KEEP_PREFIXES: &[&str] =
    &["__secure-next-auth.", "__host-next-auth.", "next-auth."];

pub const COOKIE_KEEP_SUBSTRINGS: &[&str] = &["session-token", "csrf", "auth-info", "oai-is"];

pub const COOKIE_KEEP_EXACT: &[&str] = &[
    "cf_clearance",
    "_puid",
    "oai-sc",
    "oai-client-auth-info",
    "__Secure-oai-is",
    "__Host-next-auth.csrf-token",
];

pub const COOKIE_DELETE_PREFIXES: &[&str] = &["conv_key_"];

pub const COOKIE_DELETE_ANALYTICS: &[&str] = &[
    "_ga",
    "_gid",
    "_gat",
    "_gcl_au",
    "_dd_s",
    "g_state",
    "oai-sidebar-sections",
    "oai-last-model-config",
    "oai-nav-state",
    "oai-thread-list-state",
];

pub const COOKIE_DELETE_CLOUDFLARE: &[&str] = &["__cf_bm", "_cfuvid"];

pub fn cookie_protected(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    COOKIE_KEEP_PREFIXES
        .iter()
        .any(|prefix| n.starts_with(prefix))
        || COOKIE_KEEP_SUBSTRINGS
            .iter()
            .any(|needle| n.contains(needle))
        || COOKIE_KEEP_EXACT
            .iter()
            .any(|exact| *exact == name || exact.eq_ignore_ascii_case(name))
}

pub fn cookie_delete_tier(name: &str) -> u8 {
    if cookie_protected(name) {
        return 0;
    }
    if COOKIE_DELETE_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
    {
        return 1;
    }
    let extra: HashSet<String> = std::env::var("CHECKPOINT_EXTRA_TRIM_COOKIES")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if COOKIE_DELETE_ANALYTICS.contains(&name) || extra.contains(name) {
        return 2;
    }
    if COOKIE_DELETE_CLOUDFLARE.contains(&name) {
        return 3;
    }
    0
}

pub fn cookie_deletable(name: &str) -> bool {
    cookie_delete_tier(name) > 0
}
