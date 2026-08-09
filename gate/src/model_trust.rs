use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

const MODEL_NAME_RE: &str = r"(?:(?:chatgpt[\s/-]*)?(?:gpt[\s-]?[0-9][\w.]*|o[1-4])|chatgpt[\s/-]+pro)(?:[\s-]*(?:mini|nano|pro|extended|standard|max|heavy|high|medium|low|turbo|instant|preview))?";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustVerdict {
    Ok,
    Suspect,
    Reject,
}

impl TrustVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Suspect => "suspect",
            Self::Reject => "reject",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrustClassification {
    pub verdict: TrustVerdict,
    pub reason: String,
}

fn compile(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|err| panic!("invalid regex {pattern:?}: {err}"))
}

fn weak_model_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| compile(r"(?i)\b(?:mini|nano|3\.5|turbo|instant|lite|haiku|flash|gpt-?4\w*|gpt-?3\w*|o[1-4]-?mini)\b"))
}

fn self_model_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        compile(&format!(
            r"(?i)(?:(?:\bi\s*am|\bi['’]m|\bthis is|\bpowered by|\byou(?:'re| are)\s+(?:using|talking to))\s+(?:a\s+|an\s+|the\s+|currently\s+|now\s+|running\s+on\s+|the\s+model\s+)?|\bmodel(?:\s*/\s*version|\s+identity|\s+name|\s+version)?\s*[:=]\s*)({MODEL_NAME_RE})"
        ))
    })
}

fn self_model_based_on_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        compile(&format!(
            r"(?im)^\s*(?:model(?:\s+(?:identity|name|version))?\s*[:=]\s*)?(?:(?:i\s*am|i['’]m|this is)\s+(?:a\s+|an\s+|the\s+)?)?chatgpt\b[^.\n]{{0,80}}?\bbased\s+(?:on|upon)\s+(?:the\s+)?({MODEL_NAME_RE})"
        ))
    })
}

fn gpt43_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| compile(r"gpt[\s-]?[43]\b"))
}

fn o14_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| compile(r"\bo[1-4]\b"))
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn head_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// Three-state model self-report diagnostic. Unlike `model_self_report_ok` (a fail-open boolean
/// that returns OK when no model is named), this distinguishes an explicit target claim from an
/// explicit non-target claim from no claim. The live trust verdict no longer consumes this value;
/// the parser remains for evidence and dormant legacy checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelfReport {
    /// An explicit version-agnostic ChatGPT Pro claim.
    Target(String),
    /// An explicit non-target/weak model claim (mini/nano/4o/3.5/o1-4/...).
    NonTarget(String),
    /// No explicit model self-report found in the answer head.
    Absent,
}

fn name_is_weak(name: &str) -> bool {
    weak_model_re().is_match(name)
        || gpt43_re().is_match(name)
        || o14_re().is_match(name)
        || name.contains("3.5")
}

/// True when the complete label names any numeric GPT version (or generic ChatGPT) and explicitly
/// carries the Pro tier. Effort labels are allowed but never required. Weak qualifiers are rejected
/// before this function, so `GPT-5.6 Pro mini` cannot pass.
fn label_is_target(label: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        compile(
            r"(?i)^(?:chatgpt[\s/-]+pro(?:[\s-]+(?:extended|standard|max|heavy|high|medium|low))*|(?:chatgpt[\s/-]*)?gpt[\s-]?[0-9]+(?:[.\u{00B7}][0-9]+)*(?:[\s-]+(?:pro|extended|standard|max|heavy|high|medium|low))*)$",
        )
    });
    let normalized = label.trim();
    re.is_match(normalized)
        && normalized
            .split(|c: char| c.is_whitespace() || c == '-' || c == '/')
            .any(|part| part.eq_ignore_ascii_case("pro"))
}

/// First-line strict header parser (shared by classify_self_report AND the body stripper). It
/// matches ONLY the first visible, non-empty line and accepts the documented self-report forms,
/// each anchored to the WHOLE line so prose that merely mentions a model is not a header:
///   - bare:    `GPT-5.6 Pro`              (with markdown/punctuation decoration)
///   - labeled: `Model: GPT-5.6 Pro`, `Model/version = ...`
///   - spoken:  `I am GPT-5.6 Pro`, `I'm ...`, `This is ...`, `Powered by ...`
///
/// Returns the full model label (lowercased, all qualifier words) when the first line IS such a
/// header, else None. Enforcing "on the FIRST line" closes the after-line-1 bypass (finding #1):
/// a target claim buried below line 1 does NOT count.
fn first_line_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Capture group 1 = the full label: a model name plus any number of qualifier words, so
        // weak qualifiers anywhere in the label are visible to name_is_weak / label_is_target.
        let full_label = format!(
            r"(?:{MODEL_NAME_RE})(?:[\s-]+(?:mini|nano|pro|extended|standard|max|heavy|high|medium|low|turbo|instant|preview))*"
        );
        compile(&format!(
            r"(?i)^[\s#*>`_]*(?:(?:model(?:\s*/\s*version|\s+identity|\s+name|\s+version)?\s*[:=]\s*)|(?:(?:i\s*am|i['’]m|this is|powered by)\s+(?:a\s+|an\s+|the\s+|currently\s+|now\s+|running\s+on\s+|the\s+model\s+)?))?({full_label})[\s.*_`)\]]*$"
        ))
    })
}

/// Maximum length of a first line that can be a model-report header. A genuine header
/// ("Model/version = ChatGPT GPT-5.6 Pro Standard" is short); anything longer is
/// treated as a non-header and fails closed (Absent → reject under `ask`). This cap is what
/// closes the review-r3 prefix bypass: without truncating to a prefix, a first line whose target
/// label is followed far to the right by a weak qualifier (`GPT-5.6 Pro …spaces… mini`) can never
/// be mistaken for a bare Pro header.
const MAX_HEADER_LINE_CHARS: usize = 200;

/// Extract the COMPLETE first visible line (after trimming) and, if it is a strict self-report
/// header, return the lowercased full model label. The whole first line is matched — no prefix
/// truncation (review r3): truncating with `head_chars` before the first-line match let the
/// classifier see only the Pro prefix while the body stripper saw the full `…mini` line, splitting
/// the two detectors. An over-long first line fails closed (returns None).
fn first_line_model_label(answer: &str) -> Option<String> {
    let first = answer.lines().map(str::trim).find(|l| !l.is_empty())?;
    if first.chars().count() > MAX_HEADER_LINE_CHARS {
        return None;
    }
    let caps = first_line_header_re().captures(first)?;
    caps.get(1).map(|m| m.as_str().to_ascii_lowercase())
}

pub fn classify_self_report(answer: &str) -> SelfReport {
    // STRICT, first-line-only: the model claim must be the first visible line (matches the
    // build_ask_brief contract). A claim placed after the first answer line does NOT count, so a
    // "No.\nI am GPT-5.6 Pro" cannot pass (review r2 #1).
    let Some(label) = first_line_model_label(answer) else {
        return SelfReport::Absent;
    };
    // Weak qualifier ANYWHERE in the full label wins, so "GPT-5.6 Pro mini" / "GPT-4o Pro" are
    // NonTarget. Then accept any version only when it explicitly names the Pro tier.
    if name_is_weak(&label) {
        return SelfReport::NonTarget(head_chars(&label, 140));
    }
    if label_is_target(&label) {
        return SelfReport::Target(head_chars(&label, 90));
    }
    SelfReport::NonTarget(head_chars(&label, 140))
}

pub fn model_self_report_ok(answer: &str) -> (bool, String) {
    let text = head_chars(answer, 1500);
    let mut matches: Vec<(usize, String)> = Vec::new();
    for caps in self_model_id_re().captures_iter(&text) {
        if let (Some(mm), Some(name)) = (caps.get(0), caps.get(1)) {
            matches.push((mm.start(), name.as_str().to_ascii_lowercase()));
        }
    }
    for caps in self_model_based_on_re().captures_iter(&text) {
        if let (Some(mm), Some(name)) = (caps.get(0), caps.get(1)) {
            matches.push((mm.start(), name.as_str().to_ascii_lowercase()));
        }
    }
    matches.sort_by_key(|(start, _)| *start);
    if let Some((_, name)) = matches.into_iter().next() {
        if name_is_weak(&name) {
            return (false, head_chars(&name, 140));
        }
        if label_is_target(&name) {
            return (true, head_chars(&name, 90));
        }
        return (false, head_chars(&name, 140));
    }
    (true, head_chars(&text, 80))
}

/// The default minimum non-layout answer length. Implement/review responses are substantial, so
/// a turn shorter than this is almost certainly interrupted/malformed. Plain Q&A ("ask" intent)
/// overrides this with a much smaller floor — a correct one-sentence answer is legitimately short.
pub const DEFAULT_MIN_ANSWER_CHARS: usize = 80;

/// Tunable inputs for `classify_answer_trust_params`. The live policy is timing-only and uses
/// `min_soft_s` as the retry threshold. The content fields are retained only for dormant legacy
/// diagnostics/tests while `legacy_content_checks` is false in every production caller.
#[derive(Debug, Clone)]
pub struct TrustParams {
    pub min_hard_s: f64,
    pub min_soft_s: f64,
    /// Whole-answer non-layout length floor (counts the model header). Strict for implement/review.
    pub min_chars: usize,
    /// Legacy-only self-report mode, ignored while `legacy_content_checks` is false.
    pub require_self_report: bool,
    /// Legacy-only answer-body floor, ignored while `legacy_content_checks` is false.
    pub min_body_chars: Option<usize>,
    /// Compatibility switch for the retired self-report and length gate. Production leaves this
    /// false; model selection is verified from the ChatGPT UI before submission.
    pub legacy_content_checks: bool,
}

impl Default for TrustParams {
    fn default() -> Self {
        Self {
            min_hard_s: 0.0,
            min_soft_s: 60.0,
            min_chars: DEFAULT_MIN_ANSWER_CHARS,
            require_self_report: false,
            min_body_chars: None,
            legacy_content_checks: false,
        }
    }
}

pub fn classify_answer_trust(
    answer: &str,
    elapsed_s: f64,
    min_hard_s: f64,
    min_soft_s: f64,
) -> (TrustVerdict, String) {
    classify_answer_trust_with(
        answer,
        elapsed_s,
        min_hard_s,
        min_soft_s,
        DEFAULT_MIN_ANSWER_CHARS,
    )
}

/// Back-compat wrapper: configurable length floor, legacy fail-open self-report (implement/review).
pub fn classify_answer_trust_with(
    answer: &str,
    elapsed_s: f64,
    min_hard_s: f64,
    min_soft_s: f64,
    min_chars: usize,
) -> (TrustVerdict, String) {
    classify_answer_trust_params(
        answer,
        elapsed_s,
        &TrustParams {
            min_hard_s,
            min_soft_s,
            min_chars,
            ..TrustParams::default()
        },
    )
}

/// Regex matching a SINGLE non-rendering scalar that must NOT satisfy the body floor:
///   - `\p{Mn}` nonspacing + `\p{Me}` enclosing marks (combining accents, variation selectors).
///     NOTE: `\p{Mc}` SPACING marks (e.g. Devanagari vowel signs) DO occupy width, so they are
///     intentionally NOT dropped (review r4 — narrowing `\p{M}` avoids dropping visible glyphs).
///   - `\p{Cf}` format chars (soft hyphen, ZWSP/ZWJ/BOM, bidi isolates U+2066-2069, Arabic letter
///     mark, the deprecated bidi formatting U+202A-202E, …).
///   - `\p{Cn}` UNASSIGNED scalars (e.g. U+0378) — no glyph.
///   - `\p{Default_Ignorable_Code_Point}` — the Unicode structural property for invisible/filler
///     scalars: all Hangul fillers (U+115F/U+1160/U+3164/U+FFA0), Mongolian/Khmer vowel separators,
///     variation selectors, soft hyphen, etc. Using the property (not a hand list) future-proofs
///     against new fillers (review r4 flagged the enumerated list as incomplete).
///   - Explicit ASSIGNED blanks that NO property above captures — both `\u{2800}` BRAILLE PATTERN
///     BLANK (an empty braille cell) and `\u{1D159}` MUSICAL SYMBOL NULL NOTEHEAD are category `So`
///     yet Unicode says they have no visual appearance and are explicitly NOT default-ignorable.
///     Because emoji (🙂) are ALSO `So`, no structural property separates "visible So" from
///     "blank So" — this short explicit set is unavoidable. New blank `So` scalars (if any) would
///     be added here; the residual risk is non-material (no real model emits one as its whole body,
///     and this floor is defense-in-depth atop the required first-line self-report).
///
/// Deliberately NOT included: ordinary `\p{So}` symbols (🙂 renders) and `\p{Co}` private-use
/// (may be a real glyph or tofu — a policy choice, not a rendering invariant). A real decomposed
/// grapheme like `e\u{0301}` keeps its visible base `e`. NOTE: the broad `\p{Cf}` arm
/// over-rejects a few VISIBLE format chars (e.g. U+06DD ARABIC END OF AYAH) as body — that is a
/// fail-CLOSED false reject (the safe direction for a security gate), accepted as non-material.
fn nonrendering_body_char_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        compile(r"^[\p{Mn}\p{Me}\p{Cf}\p{Cn}\p{Default_Ignorable_Code_Point}\x{2800}\x{1D159}]$")
    })
}

/// True for whitespace, control, or any non-rendering Unicode mark/format character that must NOT
/// count as visible answer body. Closes the zero-width body bypass (review r2 #3): `GPT-5.6 Pro\n
/// <ZWSP>` has no visible body; and the broader r3 finding that combining marks (U+0301) and bidi
/// isolates (U+2066) — neither whitespace, control, nor in the old enumerated list — were counted.
/// A real decomposed grapheme like `e\u{0301}` still has its base `e` counted as visible.
fn is_ignorable_body_char(c: char) -> bool {
    c.is_whitespace()
        || c.is_control()
        || nonrendering_body_char_re().is_match(c.encode_utf8(&mut [0u8; 4]))
}

/// Number of VISIBLE body characters after stripping the first-line self-report header. Uses the
/// SAME header parser as classify_self_report (review r2 #2): `Model: GPT-5.6 Pro` / `I am ...`
/// header forms are stripped, not counted as body, so a header-only answer fails min_body_chars.
fn visible_body_len_after_self_report(answer: &str) -> usize {
    let mut body_lines: Vec<&str> = Vec::new();
    let mut in_header = true;
    for line in answer.lines() {
        if in_header {
            if line.trim().is_empty() {
                continue; // skip leading blank lines
            }
            if first_line_header_re().is_match(line.trim()) {
                // Skip ALL leading self-report header lines (bare/labeled/spoken). A "header-only"
                // answer like `Model: GPT-5.6 Pro` + `I am GPT-5.6 Pro` has no real body — neither
                // line should count (review r2 #2: don't count a second self-report line as body).
                continue;
            }
            in_header = false; // first real content line ends the header block
            body_lines.push(line);
            continue;
        }
        body_lines.push(line);
    }
    body_lines
        .join("\n")
        .chars()
        .filter(|c| !is_ignorable_body_char(*c))
        .count()
}

/// Full trust classification. The live policy retries only when the answer completes before the
/// configured one-minute threshold. Self-report and length checks remain available only behind the
/// dormant `legacy_content_checks` compatibility switch.
pub fn classify_answer_trust_params(
    answer: &str,
    elapsed_s: f64,
    params: &TrustParams,
) -> (TrustVerdict, String) {
    if !params.legacy_content_checks {
        let retry_below_s = params.min_soft_s.max(0.0);
        if elapsed_s < retry_below_s {
            return (
                TrustVerdict::Suspect,
                format!(
                    "answer completed in {}s (< {}s retry threshold); retrying for the configured ChatGPT Pro policy",
                    elapsed_s as i64, retry_below_s as i64
                ),
            );
        }
        return (TrustVerdict::Ok, String::new());
    }

    if params.require_self_report {
        match classify_self_report(answer) {
            SelfReport::Target(_) => {}
            SelfReport::NonTarget(name) => {
                return (
                    TrustVerdict::Reject,
                    format!("answer self-reported a non-target model ({name:?})"),
                );
            }
            SelfReport::Absent => {
                return (
                    TrustVerdict::Reject,
                    "answer did not self-report a model on its first line; required for this intent (anti-downgrade)".to_string(),
                );
            }
        }
    } else {
        let (ok_model, claimed) = model_self_report_ok(answer);
        if !ok_model {
            return (
                TrustVerdict::Reject,
                format!("reviewer self-reported a non-target model ({claimed:?})"),
            );
        }
    }
    let min_chars = params.min_chars;
    let stripped = collapse_whitespace(answer);
    if stripped.chars().count() < min_chars {
        return (
            TrustVerdict::Reject,
            format!(
                "answer contains only {} non-layout character(s) (< {min_chars} floor); too short to be a valid response, likely an interrupted or malformed ChatGPT turn",
                stripped.chars().count()
            ),
        );
    }
    if let Some(min_body) = params.min_body_chars {
        let body_len = visible_body_len_after_self_report(answer);
        if body_len < min_body {
            return (
                TrustVerdict::Reject,
                format!(
                    "answer body has only {body_len} non-layout character(s) after the model header (< {min_body} floor); header-only or empty response"
                ),
            );
        }
    }
    let min_hard_s = params.min_hard_s;
    let min_soft_s = params.min_soft_s;
    if elapsed_s < min_hard_s {
        return (
            TrustVerdict::Reject,
            format!(
                "answer completed in {}s (< {}s HARD floor) — far too fast for the configured ChatGPT Pro policy; a silent downgrade",
                elapsed_s as i64, min_hard_s as i64
            ),
        );
    }
    if elapsed_s < min_soft_s {
        return (
            TrustVerdict::Suspect,
            format!(
                "answer completed in {}s (< {}s) — fast for the configured ChatGPT Pro policy; likely a downgrade — will retry, keeping this only if every attempt stays fast",
                elapsed_s as i64, min_soft_s as i64
            ),
        );
    }
    (TrustVerdict::Ok, String::new())
}

pub fn classify_answer_trust_default(answer: &str, elapsed_s: f64) -> (TrustVerdict, String) {
    classify_answer_trust(answer, elapsed_s, 0.0, 60.0)
}

fn reasoning_duration_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        compile(
            r"(?i)\b(?:worked|thought|reasoned|thinking)\s+for\s+(?:(\d{1,3})\s*(?:h|hr|hour)s?\s*)?(?:(\d{1,3})\s*(?:m|min|minute)s?\s*)?(?:(\d{1,3})\s*(?:s|sec|second)s?)?",
        )
    })
}

pub fn reasoning_duration_seconds(text: &str) -> u64 {
    let mut best = 0_u64;
    for caps in reasoning_duration_re().captures_iter(text) {
        let hrs = caps.get(1).and_then(|m| m.as_str().parse::<u64>().ok());
        let mins = caps.get(2).and_then(|m| m.as_str().parse::<u64>().ok());
        let secs = caps.get(3).and_then(|m| m.as_str().parse::<u64>().ok());
        if hrs.is_none() && mins.is_none() && secs.is_none() {
            continue;
        }
        let total = hrs.unwrap_or(0) * 3600 + mins.unwrap_or(0) * 60 + secs.unwrap_or(0);
        best = best.max(total);
    }
    best
}
