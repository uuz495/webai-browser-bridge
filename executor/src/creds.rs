//! Same-uid daemon credential readers for the executor.
//!
//! These files are expected to be owner-readable daemon secrets. A same-uid process can still read
//! and use them, so the lease/capability MACs raise the bar and improve auditability; they are not
//! cryptographic non-mintability against another process already running as the same uid.

use crate::http::HelperError;
use std::env;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

const DEFAULT_CONFIG_PATH: &str = "~/.webai-dispatch/config.toml";
const DEFAULT_SERVICE_TOKEN_FILE: &str = "~/.webai-dispatch/service-token";
const DEFAULT_SIGNING_KEY_FILE: &str = "~/.webai-dispatch/lease-key";

/// Return the service bearer token payload. The caller is responsible for adding the
/// `Authorization: Bearer ...` scheme. An explicit CLI/env token takes precedence over the daemon
/// service-token file.
pub fn service_bearer(explicit: Option<&str>) -> Result<Option<String>, HelperError> {
    if let Some(token) = explicit.map(str::trim).filter(|token| !token.is_empty()) {
        return Ok(Some(token.to_string()));
    }
    read_service_token(&service_token_path())
}

/// Read the daemon lease/capability signing key. Missing files mean an old daemon and are accepted;
/// present keys must contain at least 32 bytes. Errors intentionally omit paths and bytes.
pub fn signing_key() -> Result<Option<Vec<u8>>, HelperError> {
    read_signing_key(&signing_key_path())
}

fn service_token_path() -> PathBuf {
    secret_path("service_token_file", DEFAULT_SERVICE_TOKEN_FILE)
}

fn signing_key_path() -> PathBuf {
    secret_path("signing_key_file", DEFAULT_SIGNING_KEY_FILE)
}

fn secret_path(key: &str, default_path: &str) -> PathBuf {
    let config_path = default_config_path();
    let raw = config_server_string(&config_path, key).unwrap_or_else(|| default_path.to_string());
    expand_user(&raw)
}

fn read_service_token(path: &Path) -> Result<Option<String>, HelperError> {
    match fs::read_to_string(path) {
        Ok(contents) => {
            let token = contents.trim();
            if token.is_empty() {
                Err(HelperError::new(
                    "service credential file is empty",
                    "service-credential-error",
                ))
            } else {
                Ok(Some(token.to_string()))
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(_) => Err(HelperError::new(
            "failed to read service credential file",
            "service-credential-error",
        )),
    }
}

fn read_signing_key(path: &Path) -> Result<Option<Vec<u8>>, HelperError> {
    match fs::read(path) {
        Ok(key) if key.len() >= 32 => Ok(Some(key)),
        Ok(_) => Err(HelperError::new(
            "lease signing key is invalid: key must contain at least 32 bytes",
            "lease-signing-key-invalid",
        )),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(_) => Err(HelperError::new(
            "failed to read lease signing key",
            "lease-signing-key-error",
        )),
    }
}

fn default_config_path() -> PathBuf {
    env::var_os("WEBAI_DISPATCH_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| expand_user(DEFAULT_CONFIG_PATH))
}

fn config_server_string(config_path: &Path, key: &str) -> Option<String> {
    let text = fs::read_to_string(config_path).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut in_server = false;
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            in_server = line == "[server]";
            continue;
        }
        if !in_server {
            continue;
        }
        let Some((lhs, rhs)) = line.split_once('=') else {
            continue;
        };
        if lhs.trim() != key {
            continue;
        }
        if let Some(value) = parse_config_string(rhs.trim()) {
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

fn parse_config_string(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(rest) = raw.strip_prefix('"') {
        let mut out = String::new();
        let mut escaped = false;
        for ch in rest.chars() {
            if escaped {
                match ch {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
                escaped = false;
                continue;
            }
            match ch {
                '\\' => escaped = true,
                '"' => return Some(out),
                other => out.push(other),
            }
        }
        return None;
    }
    if let Some(rest) = raw.strip_prefix('\'') {
        return rest.split_once('\'').map(|(value, _)| value.to_string());
    }
    Some(raw.split_whitespace().next().unwrap_or("").to_string())
}

fn expand_user(raw: &str) -> PathBuf {
    crate::home::expand_user(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn service_bearer_prefers_explicit_token() {
        assert_eq!(
            service_bearer_with_path(Some(" cli-token "), Path::new("/definitely/missing"))
                .unwrap(),
            Some("cli-token".to_string())
        );
    }

    #[test]
    fn absent_secret_files_are_backward_compatible() {
        let missing = unique_temp_dir().join("missing-token");
        assert_eq!(read_service_token(&missing).unwrap(), None);
        assert_eq!(read_signing_key(&missing).unwrap(), None);
    }

    #[test]
    fn signing_key_rejects_short_key_without_disclosing_path_or_bytes() {
        let dir = unique_temp_dir();
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lease-key");
        fs::write(&path, b"short").unwrap();

        let err = read_signing_key(&path).unwrap_err();
        assert_eq!(err.kind, "lease-signing-key-invalid");
        assert!(!err.message.contains(path.to_str().unwrap()));
        assert!(!err.message.contains("short"));
    }

    #[test]
    fn config_override_picks_relocated_signing_key_file() {
        let dir = unique_temp_dir();
        fs::create_dir_all(&dir).unwrap();
        let key_path = dir.join("keys/relocated-lease-key");
        fs::create_dir_all(key_path.parent().unwrap()).unwrap();
        fs::write(&key_path, vec![0x42; 32]).unwrap();
        let config_path = dir.join("config.toml");
        fs::write(
            &config_path,
            format!("[server]\nsigning_key_file = \"{}\"\n", key_path.display()),
        )
        .unwrap();

        let resolved =
            secret_path_with_config(&config_path, "signing_key_file", DEFAULT_SIGNING_KEY_FILE);
        assert_eq!(resolved, key_path);
        assert_eq!(
            read_signing_key(&resolved).unwrap().unwrap(),
            vec![0x42; 32]
        );
    }

    #[test]
    fn bom_prefixed_windows_config_still_resolves_signing_key() {
        let dir = unique_temp_dir();
        fs::create_dir_all(&dir).unwrap();
        let key_path = dir.join("lease-signing-key");
        fs::write(&key_path, vec![0x24; 32]).unwrap();
        let config_path = dir.join("config.toml");
        fs::write(
            &config_path,
            format!(
                "\u{feff}[server]\nsigning_key_file = \"{}\"\n",
                key_path.display()
            ),
        )
        .unwrap();

        let resolved =
            secret_path_with_config(&config_path, "signing_key_file", DEFAULT_SIGNING_KEY_FILE);
        assert_eq!(resolved, key_path);
        assert_eq!(
            read_signing_key(&resolved).unwrap().unwrap(),
            vec![0x24; 32]
        );
    }

    fn service_bearer_with_path(
        explicit: Option<&str>,
        fallback_path: &Path,
    ) -> Result<Option<String>, HelperError> {
        if let Some(token) = explicit.map(str::trim).filter(|token| !token.is_empty()) {
            return Ok(Some(token.to_string()));
        }
        read_service_token(fallback_path)
    }

    fn secret_path_with_config(config_path: &Path, key: &str, default_path: &str) -> PathBuf {
        let raw =
            config_server_string(config_path, key).unwrap_or_else(|| default_path.to_string());
        expand_user(&raw)
    }

    fn unique_temp_dir() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        env::temp_dir().join(format!("webai-creds-test-{nanos}"))
    }
}
