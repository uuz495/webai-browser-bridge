//! Upload secret/binary content scanner (`scan-upload`: redact-or-reject).
//!
//! D8 honesty — this scanner is **best-effort defense-in-depth, NOT a cryptographic guarantee**. It
//! pattern-matches common *plaintext* secret shapes (provider key formats, `name = value` pairs,
//! Authorization headers, connection strings) so an *honest* owner does not accidentally upload a
//! credential. It does NOT and CANNOT catch every secret: values that are base64/url/hex-encoded,
//! split across a read-chunk boundary wider than the bounded streaming overlap, obfuscated, or in a
//! key shape we do not model will pass. The real control is that the owner reviews the disclosure and
//! consciously triggers the upload; this scanner only lowers the chance of an accident. Do NOT
//! describe it (in code, docs, or to users) as enforcing secrecy against a motivated same-uid party.
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

/// Global outbound secret blocking policy. Detection/redaction helpers remain available for
/// diagnostics, but WebAI uploads, archives, and prompts do not reject secret-shaped data.
pub const SECRET_BLOCKING_ENABLED: bool = false;

pub const EXCLUDED_UPLOAD_PARTS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".cache",
    "node_modules",
    "dist",
    "build",
    ".venv",
    "venv",
];

// S2 bound-by-design (D31): every NON-value separator / name / scheme span in the
// detectors is capped at DETECTOR_SPAN_BOUND bytes, so the whole-buffer detector
// cannot match a pathological huge-span form. That makes streaming parity trivial
// (both Clean) for those forms instead of relying on per-span overflow sentinels,
// which only fail-closed and never close the regex language class. Value runs keep
// their sentinels. ASCII-only bounded spans keep the byte budget exact (Rust regex
// quantifiers count Unicode scalars, but the window geometry is bytes). The window
// geometry is tied to this bound by the `max_run >= DETECTOR_SPAN_BOUND` construction
// assert: the literal `{0,256}` / `{1,256}` below MUST equal DETECTOR_SPAN_BOUND.
pub const DETECTOR_SPAN_BOUND: usize = 256;
const _: () = assert!(DETECTOR_SPAN_BOUND == 256);
const WS0: &str = r"[ \t\r\n\x0C]{0,256}";

// Keyword set for the `name = value` secret detectors (used quoted + unquoted below). These match as
// substrings of a surrounding identifier with NO word boundary, so any short/common keyword also fires
// inside ordinary identifiers. Phase 4 review suggested adding cookie/session/csrf/refresh/sid; the
// round-2 review confirmed every safe-looking variant still FALSE-POSITIVES under THIS detector:
//   bare `sid`                  -> "con-sid-er" / "in-sid-e" / "re-sid-ual"
//   bare `cookie` / `session`   -> "cookieName" / "sessionStorage"
//   `session[_-]?(token|id)`    -> "pos-sessionId" / "ob-sessionId"
//   bare `csrf`                 -> "csrfHeaderName" / "csrfFieldName" / "csrfCookieName"
//   `refresh[_-]?token`         -> "refreshTokenHeaderName" (a config name, not a secret)
// Crucially the `*_token` spellings (auth_token, refresh_token, session_token, csrf_token) are ALREADY
// covered by the existing `token` keyword, so those additions were redundant anyway. NET: not added.
// Generic cookie/session/csrf NAMES are intentionally OUT OF SCOPE under the best-effort D8 contract
// (token-SHAPED values are still caught by the JWT/provider-key detectors below). Covering the NAMES
// safely needs a separate detector with real identifier boundaries + negative cases for
// HeaderName/FieldName/CookieName — tracked as future work, not retrofitted onto this substring set.
const SECRET_KEY_WORDS: &str = r"secret|token|passwd|password|api[_-]?key|access[_-]?key|private[_-]?key|client[_-]?secret|secret[_-]?key|auth[_-]?token";
const AUTH_NAME: &str = r"(?:proxy-)?authorization";
const AUTH_CONNECTOR: &str = r#"[\s,:=>(){}\[\]'"`\\-]"#;
// Bounded ASCII (+ backslash for escaped-space `Basic\ <tok>`) scheme separator.
const AUTH_SCHEME_SEP: &str = r"[\\ \t\r\n\x0C]{1,256}";
const KNOWN_AUTH_SCHEME: &str = r"(?:basic|token|api-?key|negotiate|ntlm|digest|hawk|signature)";
const CUSTOM_AUTH_SCHEME: &str = r"[A-Za-z][A-Za-z0-9-]{1,30}";
const KNOWN_AUTH_VALUE: &str = r"[A-Za-z0-9_\-+/=]{16,}";
const CUSTOM_AUTH_VALUE: &str = r"[A-Za-z0-9._~+/=-]{16,}";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretHit {
    pub pattern: String,
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamScanConfig {
    pub overlap: usize,
    pub chunk: usize,
    pub max_run: usize,
    pub scan_content: bool,
    pub retain_all_hits: bool,
}

impl Default for StreamScanConfig {
    fn default() -> Self {
        Self {
            overlap: 2 * 1024 * 1024,
            chunk: 256 * 1024,
            max_run: 128 * 1024,
            scan_content: true,
            retain_all_hits: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamOutcome {
    Clean,
    Hits(Vec<SecretHit>),
    Overflow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamScanResult {
    pub outcome: StreamOutcome,
    pub sha256_hex: String,
    pub size: u64,
    pub saw_nul: bool,
    pub non_utf8: bool,
}

pub struct StreamingSecretScanner {
    cfg: StreamScanConfig,
    max_match_lookback: usize,
    digest: Sha256,
    size: u64,
    saw_nul: bool,
    non_utf8: bool,
    utf8_carry: Vec<u8>,
    utf8_carry_base: usize,
    window: String,
    window_base: usize,
    safe_left_edge: bool,
    pending: HashMap<(usize, String), PendingHit>,
    emitted: HashSet<(usize, usize, String)>,
    hits: Vec<SecretHit>,
    retained_patterns: HashSet<String>,
    dirty: bool,
    overflow: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingHit {
    end: usize,
    left_clear: bool,
}

// Fixed-overhead byte budget added to 6*max_run for the lookback. Must cover the
// non-value, non-max_run-span overhead of the richest single match: the auth
// object/reverse `[\s\S]{0,80}?` gap is bounded in Unicode SCALARS, so worst case
// 80*4 = 320 bytes, plus fixed literals. 512 covers that (round-5: 256 was too
// small — a reverse-auth match with an 80-scalar 4-byte gap reached ~1913 bytes,
// over the old 6*256+256 = 1792 lookback; 6*256+512 = 2048 covers it).
const MATCH_CONTEXT_SLACK: usize = 512;

fn max_match_lookback(max_run: usize) -> usize {
    max_run
        .checked_mul(6)
        .and_then(|value| value.checked_add(MATCH_CONTEXT_SLACK))
        .unwrap_or_else(|| {
            panic!(
                "invalid StreamScanConfig: 6*max_run + MATCH_CONTEXT_SLACK overflows usize \
                 (max_run={max_run})"
            )
        })
}

fn required_overlap(cfg: StreamScanConfig) -> usize {
    let doubled_chunk = cfg.chunk.checked_mul(2).unwrap_or_else(|| {
        panic!(
            "invalid StreamScanConfig: 2*chunk overflows usize (chunk={})",
            cfg.chunk
        )
    });
    max_match_lookback(cfg.max_run)
        .checked_add(doubled_chunk)
        .unwrap_or_else(|| {
            panic!(
                "invalid StreamScanConfig: 6*max_run + MATCH_CONTEXT_SLACK + 2*chunk overflows usize \
                 (max_run={}, chunk={})",
                cfg.max_run, cfg.chunk
            )
        })
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

#[derive(Clone, Copy)]
struct NamedRegex {
    name: &'static str,
    regex: &'static Regex,
}

fn compile(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|err| panic!("invalid regex {pattern:?}: {err}"))
}

fn secret_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        compile(
            r"(?i)(^|[/\\])(\.env(\..*)?|\.npmrc|\.netrc|\.pgpass|\.htpasswd|.*\.pem|.*\.key|.*\.p12|.*\.pfx|.*\.keystore|.*\.jks|id_rsa|id_dsa|id_ecdsa|id_ed25519|.*credentials.*|.*secret.*)$",
        )
    })
}

fn auth_prefix() -> String {
    let auth_inline = format!(r"{AUTH_NAME}{AUTH_CONNECTOR}{{0,80}}");
    let auth_name_value = format!(
        r#"(?:name|key)['"`]?{WS0}[:=]{WS0}['"`]?{AUTH_NAME}['"`]?[\s\S]{{0,80}}?(?:value|val)['"`]?{WS0}[:=]{WS0}['"`]?"#
    );
    format!(r"(?:{auth_inline}|{auth_name_value})")
}

fn auth_value_expr() -> String {
    format!(
        r"(?:(?P<known>{KNOWN_AUTH_SCHEME}){AUTH_SCHEME_SEP}(?P<known_value>{KNOWN_AUTH_VALUE})|(?P<custom>{CUSTOM_AUTH_SCHEME}){AUTH_SCHEME_SEP}(?P<custom_value>{CUSTOM_AUTH_VALUE}))"
    )
}

fn auth_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| compile(&format!(r"(?i){}{}", auth_prefix(), auth_value_expr())))
}

fn auth_value_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        compile(&format!(
            r#"(?i)(?:value|val)['"`]?{WS0}[:=]{WS0}['"`]?{}['"`]?[\s\S]{{0,80}}?(?:name|key)['"`]?{WS0}[:=]{WS0}['"`]?{AUTH_NAME}"#,
            auth_value_expr()
        ))
    })
}

fn basic_auth_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        compile(&format!(
            r"(?i){}basic{AUTH_SCHEME_SEP}(?P<tok>[A-Za-z0-9+/]{{4,}}={{0,2}})",
            auth_prefix()
        ))
    })
}

fn basic_auth_value_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        compile(&format!(
            r#"(?i)(?:value|val)['"`]?{WS0}[:=]{WS0}['"`]?basic{AUTH_SCHEME_SEP}(?P<tok>[A-Za-z0-9+/]{{4,}}={{0,2}})['"`]?[\s\S]{{0,80}}?(?:name|key)['"`]?{WS0}[:=]{WS0}['"`]?{AUTH_NAME}"#
        ))
    })
}

fn simple_secret_patterns() -> Vec<NamedRegex> {
    static PEM_PRIVATE_KEY: OnceLock<Regex> = OnceLock::new();
    static OPENAI_PROJECT: OnceLock<Regex> = OnceLock::new();
    static OPENAI_SECRET: OnceLock<Regex> = OnceLock::new();
    static STRIPE: OnceLock<Regex> = OnceLock::new();
    static AWS_ACCESS_KEY: OnceLock<Regex> = OnceLock::new();
    static GITHUB_PAT: OnceLock<Regex> = OnceLock::new();
    static GITHUB_SHORT: OnceLock<Regex> = OnceLock::new();
    static GITLAB_PAT: OnceLock<Regex> = OnceLock::new();
    static NPM_TOKEN: OnceLock<Regex> = OnceLock::new();
    static SLACK_TOKEN: OnceLock<Regex> = OnceLock::new();
    static SLACK_APP: OnceLock<Regex> = OnceLock::new();
    static GOOGLE_API: OnceLock<Regex> = OnceLock::new();
    static GOOGLE_OAUTH: OnceLock<Regex> = OnceLock::new();
    static JWT: OnceLock<Regex> = OnceLock::new();
    static BEARER: OnceLock<Regex> = OnceLock::new();
    static CONNECTION: OnceLock<Regex> = OnceLock::new();
    static QUOTED_SECRET_KV: OnceLock<Regex> = OnceLock::new();
    static UNQUOTED_SECRET_KV: OnceLock<Regex> = OnceLock::new();

    let quoted_secret = format!(
        r#"(?i)['"][A-Za-z0-9_-]{{0,256}}(?:{SECRET_KEY_WORDS})[A-Za-z0-9_-]{{0,256}}['"]{WS0}[:=]{WS0}['"][^'"\n]{{12,}}['"]"#
    );
    let unquoted_secret = format!(
        r#"(?i)[A-Za-z0-9_]{{0,256}}(?:{SECRET_KEY_WORDS})[A-Za-z0-9_]{{0,256}}['"]?{WS0}[:=]{WS0}['"]?[A-Za-z0-9_\-+/=]{{16,}}"#
    );

    vec![
        NamedRegex {
            name: "pem_private_key",
            regex: PEM_PRIVATE_KEY
                .get_or_init(|| compile(r"-----BEGIN [A-Z ]{0,256}PRIVATE KEY-----")),
        },
        NamedRegex {
            name: "openai_project_key",
            regex: OPENAI_PROJECT.get_or_init(|| compile(r"\bsk-proj-[A-Za-z0-9_-]{20,}\b")),
        },
        NamedRegex {
            name: "openai_secret_key",
            regex: OPENAI_SECRET.get_or_init(|| compile(r"\bsk-[A-Za-z0-9_-]{24,}\b")),
        },
        NamedRegex {
            name: "stripe_key",
            regex: STRIPE.get_or_init(|| compile(r"\b[rs]k_(?:live|test)_[A-Za-z0-9]{16,}\b")),
        },
        NamedRegex {
            name: "aws_access_key_id",
            regex: AWS_ACCESS_KEY.get_or_init(|| compile(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b")),
        },
        NamedRegex {
            name: "github_pat",
            regex: GITHUB_PAT.get_or_init(|| compile(r"\bgithub_pat_[A-Za-z0-9_]{20,}\b")),
        },
        NamedRegex {
            name: "github_token",
            regex: GITHUB_SHORT.get_or_init(|| compile(r"\bgh[pousr]_[A-Za-z0-9]{20,}\b")),
        },
        NamedRegex {
            name: "gitlab_pat",
            regex: GITLAB_PAT.get_or_init(|| compile(r"\bglpat-[A-Za-z0-9_-]{16,}\b")),
        },
        NamedRegex {
            name: "npm_token",
            regex: NPM_TOKEN.get_or_init(|| compile(r"\bnpm_[A-Za-z0-9]{30,}\b")),
        },
        NamedRegex {
            name: "slack_token",
            regex: SLACK_TOKEN.get_or_init(|| compile(r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b")),
        },
        NamedRegex {
            name: "slack_app_token",
            regex: SLACK_APP.get_or_init(|| compile(r"\bxapp-[0-9]-[A-Za-z0-9-]{8,}\b")),
        },
        NamedRegex {
            name: "google_api_key",
            regex: GOOGLE_API.get_or_init(|| compile(r"\bAIza[0-9A-Za-z_-]{35}\b")),
        },
        NamedRegex {
            name: "google_oauth_token",
            regex: GOOGLE_OAUTH.get_or_init(|| compile(r"\bya29\.[0-9A-Za-z_-]{20,}\b")),
        },
        NamedRegex {
            name: "jwt",
            regex: JWT.get_or_init(|| {
                compile(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{6,}")
            }),
        },
        NamedRegex {
            name: "bearer_token",
            regex: BEARER.get_or_init(|| {
                compile(r"(?i)\bbearer[ \t\r\n\x0C]{1,256}[A-Za-z0-9_\-./+=]{20,}")
            }),
        },
        NamedRegex {
            name: "connection_string_credentials",
            regex: CONNECTION
                .get_or_init(|| compile(r"(?i)\b[a-z][a-z0-9+.\-]{0,256}://[^\s:/@]+:[^\s:/@]+@")),
        },
        NamedRegex {
            name: "quoted_secret_assignment",
            regex: QUOTED_SECRET_KV.get_or_init(|| compile(&quoted_secret)),
        },
        NamedRegex {
            name: "unquoted_secret_assignment",
            regex: UNQUOTED_SECRET_KV.get_or_init(|| compile(&unquoted_secret)),
        },
    ]
}

fn custom_auth_value_is_secret(value: &str) -> bool {
    value
        .bytes()
        .any(|b| b.is_ascii_digit() || b == b'+' || b == b'/' || b == b'=')
}

fn auth_match_is_secret(caps: &regex::Captures<'_>) -> bool {
    if caps.name("known").is_some() {
        return true;
    }
    caps.name("custom_value")
        .map(|m| custom_auth_value_is_secret(m.as_str()))
        .unwrap_or(false)
}

fn push_auth_hits(out: &mut Vec<SecretHit>, regex: &'static Regex, text: &str, pattern: &str) {
    for caps in regex.captures_iter(text) {
        if !auth_match_is_secret(&caps) {
            continue;
        }
        if let Some(mm) = caps.get(0) {
            out.push(SecretHit {
                pattern: pattern.to_string(),
                start: mm.start(),
                end: mm.end(),
            });
        }
    }
}

pub fn scan_text_for_secrets(text: &str) -> Vec<SecretHit> {
    let mut out = Vec::new();
    for named in simple_secret_patterns() {
        for mm in named.regex.find_iter(text) {
            out.push(SecretHit {
                pattern: named.name.to_string(),
                start: mm.start(),
                end: mm.end(),
            });
        }
    }
    push_auth_hits(&mut out, auth_header_re(), text, "authorization_header");
    push_auth_hits(
        &mut out,
        auth_value_name_re(),
        text,
        "authorization_header_reverse",
    );
    for (start, end) in decoded_basic_auth_spans(text) {
        out.push(SecretHit {
            pattern: "decoded_basic_auth".to_string(),
            start,
            end,
        });
    }
    out.sort_by_key(|h| (h.start, h.end, h.pattern.clone()));
    out
}

pub fn secret_name_hit(path: &str) -> bool {
    secret_name_re().is_match(path)
}

pub fn normalized_parts(path: &Path) -> HashSet<String> {
    path.to_string_lossy()
        .split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != "." && *part != "..")
        .map(|part| part.to_ascii_lowercase())
        .collect()
}

pub fn decoded_basic_auth_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    for regex in [basic_auth_re(), basic_auth_value_name_re()] {
        for caps in regex.captures_iter(text) {
            let Some(tok) = caps.name("tok") else {
                continue;
            };
            let Ok(decoded) = STANDARD.decode(tok.as_str()) else {
                continue;
            };
            if decoded.is_empty() || !decoded.contains(&b':') {
                continue;
            }
            if decoded
                .iter()
                .all(|ch| *ch == 9 || (0x20..=0x7e).contains(ch))
            {
                if let Some(mm) = caps.get(0) {
                    spans.push((mm.start(), mm.end()));
                }
            }
        }
    }
    spans
}

fn overflow_sentinels() -> &'static [Regex] {
    static RE: OnceLock<Vec<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        // S2 bound-by-design (D31): with every non-value separator/name/scheme span
        // bounded in the DETECTORS above, overflow sentinels exist ONLY for the
        // genuine VALUE runs that can legitimately be long. Each value sentinel
        // MIRRORS its detector's bounded prefix (same bounded name/separator/scheme
        // grammar), so an input the bounded detector now treats as Clean can never
        // self-inflict a false overflow. The former separator/name/scheme sentinels
        // (3A/3C/3D-1/3D-3, name-suffix, bearer-ws, scheme-tail, PEM-label) are
        // removed — the bounded detectors make them redundant.
        let quoted_value = format!(
            r#"(?i)['"][A-Za-z0-9_-]{{0,256}}(?:{SECRET_KEY_WORDS})[A-Za-z0-9_-]{{0,256}}['"]{WS0}[:=]{WS0}['"](?P<run>[^'"\n]+)"#
        );
        let unquoted_value = format!(
            r#"(?i)[A-Za-z0-9_]{{0,256}}(?:{SECRET_KEY_WORDS})[A-Za-z0-9_]{{0,256}}['"]?{WS0}[:=]{WS0}['"]?(?P<run>[A-Za-z0-9_\-+/=]+)"#
        );
        let auth_known_or_custom = format!(r"(?:{KNOWN_AUTH_SCHEME}|{CUSTOM_AUTH_SCHEME})");
        let auth_value = format!(
            r"(?i){}{auth_known_or_custom}{AUTH_SCHEME_SEP}(?P<run>[A-Za-z0-9._~+/=-]+)",
            auth_prefix()
        );
        let auth_basic = format!(
            r"(?i){}basic{AUTH_SCHEME_SEP}(?P<run>[A-Za-z0-9+/]+)",
            auth_prefix()
        );
        // Reverse auth (value=<scheme> <value> ... name=authorization): genuine
        // value-run-before-anchor; left-anchored on value|val + scheme, bounded glue.
        let reverse_auth_value = format!(
            r#"(?i)(?:value|val)['"`]?{WS0}[:=]{WS0}['"`]?{auth_known_or_custom}{AUTH_SCHEME_SEP}(?P<run>[A-Za-z0-9._~+/=-]+)"#
        );
        let reverse_auth_basic = format!(
            r#"(?i)(?:value|val)['"`]?{WS0}[:=]{WS0}['"`]?basic{AUTH_SCHEME_SEP}(?P<run>[A-Za-z0-9+/]+)"#
        );

        vec![
            // Fixed-prefix token families: short literal prefix, one value run.
            compile(r"\bsk-proj-(?P<run>[A-Za-z0-9_-]+)"),
            compile(r"\bsk-(?P<run>[A-Za-z0-9_-]+)"),
            compile(r"\b[rs]k_(?:live|test)_(?P<run>[A-Za-z0-9]+)"),
            compile(r"\bgithub_pat_(?P<run>[A-Za-z0-9_]+)"),
            compile(r"\bgh[pousr]_(?P<run>[A-Za-z0-9]+)"),
            compile(r"\bglpat-(?P<run>[A-Za-z0-9_-]+)"),
            compile(r"\bnpm_(?P<run>[A-Za-z0-9]+)"),
            compile(r"\bxox[baprs]-(?P<run>[A-Za-z0-9-]+)"),
            compile(r"\bxapp-[0-9]-(?P<run>[A-Za-z0-9-]+)"),
            compile(r"\bya29\.(?P<run>[0-9A-Za-z_-]+)"),
            // JWT: three value-run segments.
            compile(r"\beyJ(?P<run>[A-Za-z0-9_-]+)"),
            compile(r"\beyJ[A-Za-z0-9_-]{8,}\.(?P<run>[A-Za-z0-9_-]+)"),
            compile(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.(?P<run>[A-Za-z0-9_-]+)"),
            // Bearer value, bounded whitespace separator (mirrors the detector).
            compile(r"(?i)\bbearer[ \t\r\n\x0C]{1,256}(?P<run>[A-Za-z0-9_\-./+=]+)"),
            // Connection user/password value runs, '://'-anchored; scheme tail
            // bounded to mirror the detector so a huge pseudo-scheme can't false-fire.
            compile(r"(?i)\b[a-z][a-z0-9+.\-]{0,256}://(?P<run>[^\s:/@]+)"),
            compile(r"(?i)\b[a-z][a-z0-9+.\-]{0,256}://[^\s:/@]+:(?P<run>[^\s:/@]+)"),
            // Assignment value runs, mirroring the bounded name/separator prefix.
            compile(&quoted_value),
            compile(&unquoted_value),
            // Auth value runs (forward + reverse), bounded prefixes/separators.
            compile(&auth_value),
            compile(&auth_basic),
            compile(&reverse_auth_value),
            compile(&reverse_auth_basic),
        ]
    })
    .as_slice()
}

impl StreamingSecretScanner {
    pub fn new(cfg: StreamScanConfig) -> Self {
        assert!(cfg.chunk > 0, "invalid StreamScanConfig: chunk must be > 0");
        let max_match_lookback = max_match_lookback(cfg.max_run);
        let min_overlap = required_overlap(cfg);
        // Enforce the geometry at construction (a release-build assert!, not just a
        // debug_assert): an invalid config would otherwise make the sliced scan
        // fail open. overlap must exceed 6*max_run + MATCH_CONTEXT_SLACK + 2*chunk.
        assert!(
            cfg.overlap > min_overlap,
            "invalid StreamScanConfig: overlap ({}) must be > 6*max_run + MATCH_CONTEXT_SLACK + 2*chunk \
             ({min_overlap}); max_run={}, chunk={}",
            cfg.overlap,
            cfg.max_run,
            cfg.chunk
        );
        // Bound-by-design (D31) ties detector spans to the window: each bounded glue
        // span is DETECTOR_SPAN_BOUND bytes, and a non-overflow match holds a few of
        // them plus value runs. max_run >= DETECTOR_SPAN_BOUND keeps that total within
        // the 6*max_run + MATCH_CONTEXT_SLACK lookback, so a bounded match always fits.
        assert!(
            cfg.max_run >= DETECTOR_SPAN_BOUND,
            "invalid StreamScanConfig: max_run ({}) must be >= DETECTOR_SPAN_BOUND ({DETECTOR_SPAN_BOUND})",
            cfg.max_run,
        );
        Self {
            cfg,
            max_match_lookback,
            digest: Sha256::new(),
            size: 0,
            saw_nul: false,
            non_utf8: false,
            utf8_carry: Vec::new(),
            utf8_carry_base: 0,
            window: String::new(),
            window_base: 0,
            safe_left_edge: true,
            pending: HashMap::new(),
            emitted: HashSet::new(),
            hits: Vec::new(),
            retained_patterns: HashSet::new(),
            dirty: false,
            overflow: false,
        }
    }

    // Err(()) is the intentional, content-free OVERFLOW signal; the caller maps it to
    // StreamOutcome::Overflow (a typed error here would just be re-erased at that boundary).
    #[allow(clippy::result_unit_err)]
    pub fn update(&mut self, bytes: &[u8]) -> Result<(), ()> {
        if self.overflow {
            return Err(());
        }
        for chunk in bytes.chunks(self.cfg.chunk.max(1)) {
            if self.process_raw_chunk(chunk).is_err() {
                self.overflow = true;
                return Err(());
            }
        }
        Ok(())
    }

    pub fn finish(mut self) -> StreamScanResult {
        if !self.utf8_carry.is_empty() {
            self.non_utf8 = true;
            self.utf8_carry.clear();
        }
        if !self.overflow && self.cfg.scan_content && self.scan_current_window(true, None).is_err()
        {
            self.overflow = true;
        }
        self.hits
            .sort_by_key(|hit| (hit.start, hit.end, hit.pattern.clone()));
        let outcome = if self.overflow {
            StreamOutcome::Overflow
        } else if self.dirty {
            StreamOutcome::Hits(self.hits)
        } else {
            StreamOutcome::Clean
        };
        StreamScanResult {
            outcome,
            sha256_hex: format!("{:x}", self.digest.finalize()),
            size: self.size,
            saw_nul: self.saw_nul,
            non_utf8: self.non_utf8,
        }
    }

    fn process_raw_chunk(&mut self, bytes: &[u8]) -> Result<(), ()> {
        let chunk_start = self.size as usize;
        self.digest.update(bytes);
        if self.size < 8192 {
            let remaining = (8192 - self.size) as usize;
            if bytes.iter().take(remaining).any(|byte| *byte == 0) {
                self.saw_nul = true;
            }
        }
        self.size = self.size.saturating_add(bytes.len() as u64);
        self.feed_utf8(bytes, chunk_start)
    }

    fn feed_utf8(&mut self, bytes: &[u8], bytes_base: usize) -> Result<(), ()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if self.utf8_carry.is_empty() {
            return self.process_utf8_bytes(bytes, bytes_base);
        }

        let mut combined = Vec::with_capacity(self.utf8_carry.len() + bytes.len());
        let combined_base = self.utf8_carry_base;
        combined.extend_from_slice(&self.utf8_carry);
        combined.extend_from_slice(bytes);
        self.utf8_carry.clear();
        self.process_utf8_bytes(&combined, combined_base)
    }

    fn process_utf8_bytes(&mut self, mut bytes: &[u8], mut bytes_base: usize) -> Result<(), ()> {
        while !bytes.is_empty() {
            match std::str::from_utf8(bytes) {
                Ok(text) => {
                    self.append_valid_text(bytes_base, text)?;
                    return Ok(());
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        let text =
                            std::str::from_utf8(&bytes[..valid_up_to]).expect("valid UTF-8 prefix");
                        self.append_valid_text(bytes_base, text)?;
                    }
                    if let Some(error_len) = err.error_len() {
                        self.non_utf8 = true;
                        if self.cfg.scan_content {
                            self.scan_current_window(true, None)?;
                        }
                        let next = valid_up_to + error_len;
                        bytes_base += next;
                        bytes = &bytes[next..];
                        self.reset_window(bytes_base);
                    } else {
                        self.utf8_carry.extend_from_slice(&bytes[valid_up_to..]);
                        self.utf8_carry_base = bytes_base + valid_up_to;
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }

    fn append_valid_text(&mut self, start: usize, text: &str) -> Result<(), ()> {
        if text.is_empty() || !self.cfg.scan_content {
            return Ok(());
        }
        let expected = self.window_base + self.window.len();
        if self.window.is_empty() {
            self.window_base = start;
            self.safe_left_edge = true;
        } else if expected != start {
            self.reset_window(start);
        }
        self.window.push_str(text);
        self.scan_current_window(false, Some(start))?;
        self.evict_window();
        Ok(())
    }

    fn reset_window(&mut self, next_base: usize) {
        self.window.clear();
        self.window_base = next_base;
        self.safe_left_edge = true;
        self.pending.clear();
        self.evict_dedup_keys();
    }

    fn evict_window(&mut self) {
        if self.window.len() <= self.cfg.overlap {
            return;
        }
        let mut drain = self.window.len() - self.cfg.overlap;
        while drain < self.window.len() && !self.window.is_char_boundary(drain) {
            drain += 1;
        }
        if drain == 0 {
            return;
        }
        self.window.drain(..drain);
        self.window_base += drain;
        self.safe_left_edge = false;
        self.evict_dedup_keys();
    }

    fn evict_dedup_keys(&mut self) {
        let base = self.window_base;
        self.emitted.retain(|(_, end, _)| *end >= base);
        self.pending.retain(|_, pending| pending.end >= base);
    }

    fn scan_current_window(
        &mut self,
        final_flush: bool,
        new_bytes_start: Option<usize>,
    ) -> Result<(), ()> {
        if !self.cfg.scan_content || self.window.is_empty() {
            self.pending.clear();
            return Ok(());
        }

        let window_end = self.window_base + self.window.len();
        let scan_anchor = new_bytes_start.unwrap_or(window_end);
        let logical_scan_start = scan_anchor.saturating_sub(self.max_match_lookback);

        // Include one byte of real left context so regex left-boundary decisions at
        // the logical slice edge are not made against the artificial start of the
        // sliced string. floor_char_boundary may include up to three more bytes for
        // UTF-8, still inside the MATCH_CONTEXT_SLACK budget.
        let scan_start = logical_scan_start.saturating_sub(1);
        let scan_rel_start =
            floor_char_boundary(&self.window, scan_start.saturating_sub(self.window_base));
        let scan_start = self.window_base + scan_rel_start;

        let scan_text = &self.window[scan_rel_start..];
        if self.overflow_run_present(scan_text) {
            self.overflow = true;
            return Err(());
        }

        let hits = scan_text_for_secrets(scan_text);
        for rel in hits {
            let start = scan_start + rel.start;
            let end = scan_start + rel.end;
            let pattern = rel.pattern;
            let pending_key = (start, pattern.clone());

            let left_clear_at_window_edge =
                self.safe_left_edge || self.window_base == 0 || start > self.window_base;
            let left_clear_at_scan_edge = rel.start > 0 || scan_start == self.window_base;
            let left_clear = left_clear_at_window_edge && left_clear_at_scan_edge;

            let previous_left_clear = self
                .pending
                .get(&pending_key)
                .map(|pending| pending.left_clear)
                .unwrap_or(false);

            self.pending.insert(
                pending_key,
                PendingHit {
                    end,
                    left_clear: left_clear || previous_left_clear,
                },
            );
        }

        self.emit_ready_pending(final_flush, window_end);
        Ok(())
    }

    fn emit_ready_pending(&mut self, final_flush: bool, window_end: usize) {
        let pending = std::mem::take(&mut self.pending);
        for ((start, pattern), hit) in pending {
            if hit.end < self.window_base {
                continue;
            }

            let stable_right = final_flush || window_end.saturating_sub(hit.end) > self.cfg.max_run;

            if hit.left_clear && stable_right {
                self.emit_hit(SecretHit {
                    pattern,
                    start,
                    end: hit.end,
                });
            } else {
                self.pending.insert((start, pattern), hit);
            }
        }
    }

    fn overflow_run_present(&self, text: &str) -> bool {
        if self.cfg.max_run == 0 {
            return true;
        }
        overflow_sentinels().iter().any(|regex| {
            regex.captures_iter(text).any(|caps| {
                caps.name("run")
                    .map(|run| run.as_str().len() >= self.cfg.max_run)
                    .unwrap_or(false)
            })
        })
    }

    fn emit_hit(&mut self, hit: SecretHit) {
        let key = (hit.start, hit.end, hit.pattern.clone());
        if !self.emitted.insert(key) {
            return;
        }
        self.dirty = true;
        if self.cfg.retain_all_hits || self.retained_patterns.insert(hit.pattern.clone()) {
            self.hits.push(hit);
        }
    }
}

fn merge_spans(mut spans: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in spans {
        if start >= end {
            continue;
        }
        match merged.last_mut() {
            Some((_, last_end)) if start <= *last_end => {
                *last_end = (*last_end).max(end);
            }
            _ => merged.push((start, end)),
        }
    }
    merged
}

pub fn redact_text(text: &str) -> (String, Vec<SecretHit>) {
    const PLACEHOLDER: &str = "[REDACTED_SECRET]";
    let mut current = text.to_string();
    let mut first_hits = Vec::new();
    for round in 0..16 {
        let hits = scan_text_for_secrets(&current);
        if round == 0 {
            first_hits = hits.clone();
        }
        if hits.is_empty() {
            break;
        }
        let spans = merge_spans(hits.iter().map(|h| (h.start, h.end)).collect());
        let mut next = String::with_capacity(current.len());
        let mut cursor = 0;
        for (start, end) in spans {
            next.push_str(&current[cursor..start]);
            next.push_str(PLACEHOLDER);
            cursor = end;
        }
        next.push_str(&current[cursor..]);
        current = next;
    }
    (current, first_hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_auth_filter_rejects_only_token_shaped_values() {
        assert!(!scan_text_for_secrets(
            "Authorization: SSWS 00QCjAl4MlV-WPXM-1234567890HmjFx-vbGua"
        )
        .is_empty());
        assert!(scan_text_for_secrets("Authorization: See documentation_for_the_flow").is_empty());
    }
}

#[cfg(test)]
mod finding4_streaming_perf_tests {
    use super::*;

    fn small_test_config() -> StreamScanConfig {
        StreamScanConfig {
            overlap: 4096,
            chunk: 13,
            max_run: 256,
            scan_content: true,
            retain_all_hits: true,
        }
    }

    fn assert_streaming_parity_for_all_splits(text: &str) {
        let expected = scan_text_for_secrets(text);
        let bytes = text.as_bytes();

        for split in 0..=bytes.len() {
            let mut scanner = StreamingSecretScanner::new(small_test_config());
            scanner.update(&bytes[..split]).unwrap();
            scanner.update(&bytes[split..]).unwrap();

            let result = scanner.finish();
            let actual = match result.outcome {
                StreamOutcome::Clean => Vec::new(),
                StreamOutcome::Hits(hits) => hits,
                StreamOutcome::Overflow => {
                    panic!("streaming scanner overflowed non-overflow input at split {split}")
                }
            };

            assert_eq!(
                actual, expected,
                "streaming/whole-buffer secret parity mismatch at split {split} for {text:?}"
            );
        }
    }

    #[test]
    fn sliced_scanner_preserves_whole_buffer_parity_for_boundary_detectors() {
        let cases = [
            "-----BEGIN PRIVATE KEY-----",
            "Authorization: Basic dXNlcjpwYXNz",
            "Authorization: token abcdefghijklmnop",
            "Authorization: Bearer ABCDEFGHIJKLMNOPQRSTUVWX",
            "sk-ABCDEFGHIJKLMNOPQRSTUVWX",
            "eyJabcdefgh.ijklmnop.qrstuv",
            "postgresql://user-name:pass-word@example.com/db",
            "\"api_key\" = \"abcdefghijkl\"",
            "api_key = \"ABCDEFGHIJKLMNOP\"",
            "name='Authorization'\r\nvalue='Basic dXNlcjpwYXNz'",
            "emoji: \u{1f980} api_key = \"ABCDEFGHIJKLMNOP\"",
        ];

        for case in cases {
            assert_streaming_parity_for_all_splits(case);
        }
    }

    #[test]
    fn pending_hit_emits_by_stored_coordinates_without_rediscovery() {
        let cfg = StreamScanConfig {
            overlap: 4096,
            chunk: 8,
            max_run: 256,
            scan_content: true,
            retain_all_hits: true,
        };

        let mut scanner = StreamingSecretScanner::new(cfg);
        scanner.window = "x".repeat(700);
        scanner.window_base = 0;
        scanner.safe_left_edge = true;
        scanner.pending.insert(
            (10, "stored_only".to_string()),
            PendingHit {
                end: 20,
                left_clear: true,
            },
        );

        scanner.scan_current_window(false, Some(700)).unwrap();

        assert_eq!(
            scanner.hits,
            vec![SecretHit {
                pattern: "stored_only".to_string(),
                start: 10,
                end: 20,
            }]
        );
    }

    #[test]
    fn sliced_overflow_detection_fires_when_anchor_precedes_new_bytes() {
        let cfg = StreamScanConfig {
            overlap: 4096,
            chunk: 8,
            max_run: 256,
            scan_content: true,
            retain_all_hits: true,
        };

        let mut scanner = StreamingSecretScanner::new(cfg);
        let prefix = format!("bearer {}", "A".repeat(cfg.max_run - 1));
        scanner.update(prefix.as_bytes()).unwrap();

        assert!(scanner.update(b"A").is_err());
    }

    #[test]
    #[should_panic(expected = "invalid StreamScanConfig: overlap")]
    fn invalid_geometry_panics_in_release_builds() {
        let _ = StreamingSecretScanner::new(StreamScanConfig {
            overlap: 128,
            chunk: 8,
            max_run: 64,
            scan_content: true,
            retain_all_hits: true,
        });
    }
}
