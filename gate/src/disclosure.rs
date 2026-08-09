use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisclosureManifest {
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default)]
    pub entries: Vec<DisclosureEntry>,
    #[serde(default)]
    pub overrides: DisclosureOverrides,
    #[serde(default)]
    pub uploaded_artifacts: Vec<UploadedArtifact>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisclosureEntry {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub source: String,
    #[serde(default, alias = "staged_name", alias = "staged-name")]
    pub staged: String,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub sha256: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadedArtifact {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub sha256: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisclosureOverrides {
    #[serde(default)]
    pub allow_secret_like_upload: bool,
    #[serde(default)]
    pub allow_binary_upload: bool,
    #[serde(default)]
    pub allow_large_upload: bool,
    #[serde(default)]
    pub skip_secret_scan_for_temporary_chat: bool,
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

fn split_url(url: &str) -> Option<(&str, &str, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    let slash = rest.find('/').unwrap_or(rest.len());
    let host = &rest[..slash];
    let path_query = if slash < rest.len() {
        &rest[slash..]
    } else {
        "/"
    };
    Some((scheme, host, path_query))
}

fn host_without_port(host: &str) -> &str {
    let host = host.rsplit('@').next().unwrap_or(host);
    if let Some((h, p)) = host.rsplit_once(':') {
        if !h.contains(':') && p.chars().all(|c| c.is_ascii_digit()) {
            return h;
        }
    }
    host
}

pub fn is_temporary_chat_url(url: &str) -> bool {
    let Some((scheme, host, path_query)) = split_url(url.trim()) else {
        return false;
    };
    // URL schemes are case-insensitive (RFC 3986 §3.1), so compare case-insensitively — an
    // `HTTPS://chatgpt.com/?temporary-chat=true` is still a valid https temporary chat. The TS
    // runner's isTemporaryChatUrl already gets this for free (URL.protocol is normalized to
    // lowercase); this keeps the gate at parity.
    if !scheme.eq_ignore_ascii_case("https")
        || !host_without_port(host).eq_ignore_ascii_case("chatgpt.com")
    {
        return false;
    }
    let query = path_query
        .split_once('?')
        .map(|(_, q)| q.split('#').next().unwrap_or(q));
    let Some(query) = query else { return false };
    let has_temp_flag = query.split('&').any(|pair| {
        let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        percent_decode(raw_key, true) == "temporary-chat"
            && percent_decode(raw_value, true) == "true"
    });
    if !has_temp_flag {
        return false;
    }
    // Reject PERSISTENT conversation routes even with temporary-chat=true. A real temporary
    // chat is at the root path; saved conversations live at /c/<id> (also /g/<gizmo>/c/<id>,
    // /share/<id>, /gpts...). Appending the query param to one does not make it ephemeral, so
    // the secret-content skip must not trust it (review C2). Keep parity with the TS runner's
    // isTemporaryChatUrl.
    let path = path_query
        .split(['?', '#'])
        .next()
        .unwrap_or("/")
        .trim_end_matches('/');
    if path.is_empty() {
        return true;
    }
    let head = path.trim_start_matches('/');
    let first = head.split('/').next().unwrap_or("").to_ascii_lowercase();
    !matches!(first.as_str(), "c" | "g" | "share" | "gpt" | "gpts")
}

fn display_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for ch in path.chars() {
        let strip = matches!(
            ch as u32,
            0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x206F | 0xFEFF
        );
        if strip {
            continue;
        }
        match ch {
            '`' => {}
            '|' => out.push_str(r"\|"),
            '\n' | '\r' | '\t' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

fn sha_prefix(value: &str) -> String {
    value.chars().take(16).collect()
}

pub fn render_disclosure(manifest: &DisclosureManifest, url: &str, zipped: bool) -> String {
    let is_temp = is_temporary_chat_url(url);
    let temp = if is_temp {
        "yes (per OpenAI Temporary Chat FAQ: not shown in history, not used to improve models; may be retained up to 30 days for safety/legal/security; uploaded files may have separate retention)".to_string()
    } else {
        "NO -- destination is NOT a temporary chat!".to_string()
    };

    let mut bypassed = Vec::new();
    if manifest.overrides.allow_secret_like_upload {
        bypassed.push("secret-content scan");
    }
    if manifest.overrides.allow_binary_upload {
        bypassed.push("binary/non-UTF-8 check");
    }
    if manifest.overrides.allow_large_upload {
        bypassed.push("size cap");
    }
    let scan_line = if !bypassed.is_empty() {
        format!(
            "Secret scan   : OVERRIDDEN — bypassed by owner --allow-* flags: {}. Review these files manually before upload.",
            bypassed.join(", ")
        )
    } else if manifest.overrides.skip_secret_scan_for_temporary_chat && is_temp {
        "Secret scan   : SKIPPED — destination is confirmed temporary chat; secret-looking path/content checks were not applied.".to_string()
    } else if manifest.overrides.skip_secret_scan_for_temporary_chat {
        "Secret scan   : INVALID CONFIG — temporary-chat skip was requested but destination is not a temporary chat.".to_string()
    } else {
        "Secret scan   : PASSED (each source cleared the secret/binary/size/symlink preflight)"
            .to_string()
    };

    let carrier_bytes: u64 = manifest.uploaded_artifacts.iter().map(|u| u.bytes).sum();
    let mut lines = vec![
        "================= EXTERNAL REVIEW DISCLOSURE =================".to_string(),
        format!("Destination   : {url}"),
        "Third party   : OpenAI / ChatGPT (data leaves this machine to a third party)".to_string(),
        format!("Temporary chat: {temp}"),
        scan_line,
        format!(
            "Bundled as zip: {}",
            if zipped {
                "yes (attachments-bundle.zip; each entry pre-validated)"
            } else {
                "no"
            }
        ),
        format!("Source bytes  : {}", manifest.total_bytes),
        format!("Carrier bytes : {carrier_bytes}"),
        format!("Files ({}):", manifest.entries.len()),
    ];
    for entry in &manifest.entries {
        let role = if entry.role.is_empty() {
            "?"
        } else {
            &entry.role
        };
        let staged = if entry.staged.is_empty() {
            "?"
        } else {
            &entry.staged
        };
        lines.push(format!(
            "  - [{role}] {staged}  {} B  sha256:{}...",
            entry.bytes,
            sha_prefix(&entry.sha256)
        ));
        let source = if entry.source.is_empty() {
            "?"
        } else {
            &entry.source
        };
        lines.push(format!("        from: {}", display_path(source)));
    }
    if !manifest.uploaded_artifacts.is_empty() {
        lines.push(format!(
            "Actually uploaded ({} carrier file(s) — exactly these bytes leave):",
            manifest.uploaded_artifacts.len()
        ));
        for artifact in &manifest.uploaded_artifacts {
            let name = if artifact.name.is_empty() {
                "?"
            } else {
                &artifact.name
            };
            lines.push(format!(
                "  * {name}  {} B  sha256:{}...",
                artifact.bytes,
                sha_prefix(&artifact.sha256)
            ));
        }
    }
    lines.push("=============================================================".to_string());
    lines.join("\n")
}
