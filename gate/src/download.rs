use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::OnceLock;

pub const DOWNLOAD_MANIFEST_START: &str = "DOWNLOAD-MANIFEST";
pub const DOWNLOAD_MANIFEST_END: &str = "END-DOWNLOAD-MANIFEST";
pub const INTERPRETER_DOWNLOAD_MARKER: &str = "/interpreter/download";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadManifestEntry {
    pub sha256: String,
    pub path: String,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadVerification {
    Keep,
    Mismatch,
    Missing,
}

impl DownloadVerification {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::Mismatch => "mismatch",
            Self::Missing => "missing",
        }
    }
}

fn compile(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|err| panic!("invalid regex {pattern:?}: {err}"))
}

fn sha256_hex_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| compile(r"^[a-fA-F0-9]{64}$"))
}

fn manifest_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| compile(r"^([a-fA-F0-9]{64})\s+(.+?)\s*$"))
}

fn interpreter_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| compile(r"^/backend-api/conversation/[^/]+/interpreter/download$"))
}

fn estuary_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| compile(r"^/backend-api/estuary/content$"))
}

fn percent_decode(input: &str, plus_as_space: bool) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h1 = (bytes[i + 1] as char).to_digit(16);
            let h2 = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h1), Some(h2)) = (h1, h2) {
                out.push(((h1 << 4) | h2) as u8);
                i += 3;
                continue;
            }
        }
        if plus_as_space && bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn split_url(url: &str) -> Option<(&str, &str, &str, &str)> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let slash = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..slash];
    let path_query_fragment = if slash < rest.len() {
        &rest[slash..]
    } else {
        "/"
    };
    let path_query = path_query_fragment
        .split('#')
        .next()
        .unwrap_or(path_query_fragment);
    let (path, query) = path_query.split_once('?').unwrap_or((path_query, ""));
    Some((scheme, authority, path, query))
}

fn host_without_port(authority: &str) -> &str {
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    if let Some((host, port)) = authority.rsplit_once(':') {
        if !host.contains(':') && port.chars().all(|c| c.is_ascii_digit()) {
            return host;
        }
    }
    authority
}

fn query_values(query: &str, wanted_key: &str) -> Vec<String> {
    let mut values = Vec::new();
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(key, true) == wanted_key {
            values.push(percent_decode(value, true));
        }
    }
    values
}

pub fn url_path_has_traversal(path: &str) -> bool {
    let decoded = percent_decode(path, false).replace('\\', "/");
    decoded.contains('\0') || decoded.split('/').any(|part| part == "..")
}

pub fn safe_download_basename(name: &str) -> Option<String> {
    let mut raw = name
        .trim()
        .trim_matches(|c| matches!(c, '`' | '\'' | '"' | '<' | '>' | '(' | ')' | '[' | ']'))
        .to_string();
    if raw.is_empty() || raw.contains('\0') {
        return None;
    }
    raw = percent_decode(&raw, false).replace('\\', "/");
    let base = raw.rsplit('/').next().unwrap_or("");
    if base.is_empty() || base == "." || base == ".." || base.contains('/') || base.contains('\0') {
        return None;
    }
    Some(base.chars().take(240).collect())
}

pub fn normalized_download_manifest_path(raw_path: &str) -> Option<(String, String)> {
    let value = raw_path
        .trim()
        .trim_matches(|c| matches!(c, '`' | '\'' | '"' | '<' | '>' | '(' | ')' | '[' | ']'))
        .replace('\\', "/");
    if value.is_empty() || value.contains('\0') || value.starts_with('/') {
        return None;
    }
    let bytes = value.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return None;
    }
    let parts: Vec<&str> = value.split('/').collect();
    if parts.is_empty()
        || parts
            .iter()
            .any(|part| part.is_empty() || *part == "." || *part == "..")
    {
        return None;
    }
    let name = safe_download_basename(parts.last().copied().unwrap_or_default())?;
    Some((parts.join("/"), name))
}

fn parse_download_manifest_lines(lines: &[String]) -> Vec<DownloadManifestEntry> {
    let mut out = Vec::new();
    let mut seen_names = std::collections::HashSet::new();
    for line in lines {
        let stripped = line.trim();
        if stripped.is_empty() {
            continue;
        }
        let Some(caps) = manifest_line_re().captures(stripped) else {
            continue;
        };
        let Some(sha) = caps.get(1) else { continue };
        let Some(path_match) = caps.get(2) else {
            continue;
        };
        let Some((path, name)) = normalized_download_manifest_path(path_match.as_str()) else {
            continue;
        };
        if !seen_names.insert(name.clone()) {
            continue;
        }
        out.push(DownloadManifestEntry {
            sha256: sha.as_str().to_ascii_lowercase(),
            path,
            name,
        });
    }
    out
}

pub fn parse_download_manifest(reply_text: &str) -> Vec<DownloadManifestEntry> {
    let mut body_lines = Vec::new();
    let mut in_manifest = false;
    for line in reply_text.lines() {
        let marker = line.trim();
        if !in_manifest {
            if marker == DOWNLOAD_MANIFEST_START {
                in_manifest = true;
            }
            continue;
        }
        if marker == DOWNLOAD_MANIFEST_END {
            in_manifest = false;
            continue;
        }
        body_lines.push(line.to_string());
    }
    parse_download_manifest_lines(&body_lines)
}

pub fn classify_download_verification(
    expected: Option<&str>,
    actual: Option<&str>,
) -> DownloadVerification {
    let exp = expected.unwrap_or("").trim().to_ascii_lowercase();
    let got = actual.unwrap_or("").trim().to_ascii_lowercase();
    if got.is_empty() {
        return DownloadVerification::Missing;
    }
    if sha256_hex_re().is_match(&exp) && exp == got {
        DownloadVerification::Keep
    } else {
        DownloadVerification::Mismatch
    }
}

pub fn manifest_entry_by_name(
    entries: &[DownloadManifestEntry],
) -> BTreeMap<String, DownloadManifestEntry> {
    let mut out = BTreeMap::new();
    for entry in entries {
        let Some(name) = safe_download_basename(&entry.name) else {
            continue;
        };
        let expected = entry.sha256.trim().to_ascii_lowercase();
        if !sha256_hex_re().is_match(&expected) {
            continue;
        }
        out.insert(
            name.clone(),
            DownloadManifestEntry {
                sha256: expected,
                path: if entry.path.is_empty() {
                    name.clone()
                } else {
                    entry.path.clone()
                },
                name,
            },
        );
    }
    out
}

pub fn sandbox_path_from_href(raw: &str) -> Option<String> {
    let value = percent_decode(raw.trim(), false).replace('\\', "/");
    if value.contains('\0') || !value.starts_with("/mnt/data/") || url_path_has_traversal(&value) {
        return None;
    }
    let name = safe_download_basename(&value)?;
    if value != format!("/mnt/data/{name}") {
        return None;
    }
    Some(value)
}

pub fn is_sandbox_mnt_data_href(href: &str) -> bool {
    let Some(rest) = href.strip_prefix("sandbox:") else {
        return false;
    };
    sandbox_path_from_href(rest).is_some()
}

pub fn chatgpt_interpreter_download_reject_reason(url: &str) -> Option<String> {
    let Some((scheme, authority, path, query)) = split_url(url) else {
        return Some("invalid-url".to_string());
    };
    if scheme != "https" {
        return Some("non-https".to_string());
    }
    if !host_without_port(authority).eq_ignore_ascii_case("chatgpt.com") {
        return Some("non-chatgpt-host".to_string());
    }
    if url_path_has_traversal(path) {
        return Some("path-traversal".to_string());
    }
    if !interpreter_path_re().is_match(path) {
        return Some("path-mismatch".to_string());
    }
    let sandbox_paths = query_values(query, "sandbox_path");
    if sandbox_paths.first().map(|v| v.is_empty()).unwrap_or(true) {
        return Some("missing-sandbox-path".to_string());
    }
    if sandbox_path_from_href(&sandbox_paths[0]).is_none() {
        return Some("invalid-sandbox-path".to_string());
    }
    None
}

pub fn is_chatgpt_interpreter_download_url(url: &str) -> bool {
    chatgpt_interpreter_download_reject_reason(url).is_none()
}

pub fn is_chatgpt_estuary_content_url(url: &str) -> bool {
    let Some((scheme, authority, path, _query)) = split_url(url) else {
        return false;
    };
    scheme == "https"
        && host_without_port(authority).eq_ignore_ascii_case("chatgpt.com")
        && !url_path_has_traversal(path)
        && estuary_path_re().is_match(path)
}

pub fn is_files_oaiusercontent_download_url(url: &str) -> bool {
    let Some((scheme, authority, path, _query)) = split_url(url) else {
        return false;
    };
    scheme == "https"
        && host_without_port(authority).eq_ignore_ascii_case("files.oaiusercontent.com")
        && !url_path_has_traversal(path)
}
