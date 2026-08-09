use crate::http::HelperError;
use std::fs;
use std::path::{Path, PathBuf};

pub fn write_disclosure(
    out_dir: &Path,
    attachments: &[PathBuf],
    omitted: &[String],
    base_url: &str,
) -> Result<PathBuf, HelperError> {
    let mut lines = vec![
        "================= EXTERNAL UPLOAD DISCLOSURE =================".to_string(),
        format!(
            "Destination   : {base_url} -> webai-dispatch daemon -> ChatGPT (data leaves this machine)"
        ),
        "Channel       : ChatGPT persistent conversation by default; --tmp uses the legacy temporary-chat path"
            .to_string(),
        format!("Files ({}):", attachments.len()),
    ];
    for path in attachments {
        let size = path.metadata().map_err(HelperError::from)?.len();
        lines.push(format!("  - {}  ({size} bytes)", path.display()));
    }
    if !omitted.is_empty() {
        lines.push(format!(
            "Omitted ({}) [failed safety gate, NOT uploaded]:",
            omitted.len()
        ));
        for item in omitted {
            lines.push(format!("  - {item}"));
        }
    }
    lines.push("Secret scan   : disabled for owner-trusted private GitHub handoff uploads; legacy --tmp may still run upload preflight".to_string());
    lines.push("=============================================================".to_string());
    let text = format!("{}\n", lines.join("\n"));
    let path = out_dir.join("disclosure.txt");
    fs::write(&path, text).map_err(HelperError::from)?;
    Ok(path)
}
