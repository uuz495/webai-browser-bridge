use crate::provider::ProviderError;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedKey {
    pub value: String,
    pub index: usize,
}

#[derive(Debug, Clone)]
pub struct RoundRobinKeyPool {
    keys: Vec<String>,
    next: usize,
}

impl RoundRobinKeyPool {
    pub fn new(keys: Vec<String>) -> Result<Self, ProviderError> {
        if keys.is_empty() {
            return Err(ProviderError::ModelConfig(
                "at least one NVIDIA API key is required".to_string(),
            ));
        }
        Ok(Self { keys, next: 0 })
    }

    pub fn size(&self) -> usize {
        self.keys.len()
    }

    pub fn select(&mut self) -> SelectedKey {
        let index = self.next % self.keys.len();
        self.next += 1;
        SelectedKey {
            value: self.keys[index].clone(),
            index,
        }
    }

    pub fn select_many(&mut self, count: usize) -> Vec<SelectedKey> {
        let attempts = count.max(1).min(self.keys.len());
        (0..attempts).map(|_| self.select()).collect()
    }
}

#[derive(Debug, Clone)]
pub struct NvidiaKeySource {
    env_path: PathBuf,
    explicit_key_file: Option<PathBuf>,
}

impl NvidiaKeySource {
    pub fn new(env_path: PathBuf, explicit_key_file: Option<PathBuf>) -> Self {
        Self {
            env_path,
            explicit_key_file,
        }
    }

    pub fn env_path(&self) -> &Path {
        &self.env_path
    }

    pub fn explicit_key_file(&self) -> Option<&Path> {
        self.explicit_key_file.as_deref()
    }

    pub fn load_keys(&self) -> Result<Vec<String>, ProviderError> {
        load_keys_from_sources(&self.env_path, self.explicit_key_file.as_deref())
    }
}

pub fn load_keys_from_sources(
    env_path: &Path,
    explicit_key_file: Option<&Path>,
) -> Result<Vec<String>, ProviderError> {
    let mut keys = Vec::new();
    if let Some(path) = explicit_key_file {
        keys.extend(load_key_file(path)?);
    }

    let env_file = read_env_file(env_path)?;
    if let Some(raw_keys) = env_file.get("NVAPI_KEYS") {
        keys.extend(split_keys(raw_keys));
    }
    if let Some(path) = env_file
        .get("NVAPI_KEY_FILE")
        .filter(|value| !value.trim().is_empty())
    {
        keys.extend(load_key_file(&expand_tilde(Path::new(path))?)?);
    }

    let keys = dedupe(keys);
    if keys.is_empty() {
        return Err(ProviderError::ModelConfig(format!(
            "no NVIDIA API keys configured; expected NVAPI_KEYS or NVAPI_KEY_FILE in {}, or providers.nvidia_key_file",
            env_path.display()
        )));
    }
    Ok(keys)
}

pub fn read_env_file(path: &Path) -> Result<HashMap<String, String>, ProviderError> {
    let mut data = HashMap::new();
    if !path.exists() {
        return Ok(data);
    }
    let content = fs::read_to_string(path).map_err(|source| {
        ProviderError::ModelConfig(format!(
            "failed to read NVIDIA env file {}: {source}",
            path.display()
        ))
    })?;
    for line in content.lines() {
        let stripped = line.trim();
        if stripped.is_empty() || stripped.starts_with('#') || !stripped.contains('=') {
            continue;
        }
        let Some((key, value)) = stripped.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        data.insert(
            key.to_string(),
            strip_one_quote_layer(value.trim()).to_string(),
        );
    }
    Ok(data)
}

fn split_keys(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn dedupe(values: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for value in values {
        if seen.insert(value.clone()) {
            out.push(value);
        }
    }
    out
}

fn load_key_file(path: &Path) -> Result<Vec<String>, ProviderError> {
    let expanded = expand_tilde(path)?;
    let content = fs::read_to_string(&expanded).map_err(|source| {
        ProviderError::ModelConfig(format!(
            "failed to read NVAPI_KEY_FILE {}: {source}",
            expanded.display()
        ))
    })?;
    Ok(content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(ToString::to_string)
        .collect())
}

fn strip_one_quote_layer(value: &str) -> &str {
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

fn expand_tilde(path: &Path) -> Result<PathBuf, ProviderError> {
    let raw = path.to_string_lossy();
    if raw == "~" {
        return home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return Ok(home_dir()?.join(rest));
    }
    Ok(path.to_path_buf())
}

fn home_dir() -> Result<PathBuf, ProviderError> {
    crate::config::home_dir()
        .map_err(|_| ProviderError::ModelConfig("could not determine home directory".to_string()))
}

#[cfg(test)]
mod tests {
    use super::{load_keys_from_sources, read_env_file, RoundRobinKeyPool};
    use std::fs;
    use uuid::Uuid;

    #[test]
    fn round_robin_key_pool_selects_in_order_and_dedupes_sources() {
        let dir = std::env::temp_dir().join(format!("webai-keypool-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let key_file = dir.join("keys.txt");
        fs::write(&key_file, "# ignored\nalpha\nbeta\nalpha\n").unwrap();
        let env_file = dir.join("nvidia.env");
        fs::write(
            &env_file,
            format!(
                "NVAPI_KEYS=beta,gamma\nNVAPI_KEY_FILE='{}'\n",
                key_file.display()
            ),
        )
        .unwrap();

        let keys = load_keys_from_sources(&env_file, None).unwrap();
        assert_eq!(keys, vec!["beta", "gamma", "alpha"]);

        let mut pool = RoundRobinKeyPool::new(keys).unwrap();
        assert_eq!(pool.size(), 3);
        assert_eq!(pool.select().value, "beta");
        assert_eq!(pool.select().value, "gamma");
        assert_eq!(pool.select().value, "alpha");
        assert_eq!(pool.select_many(2)[0].value, "beta");

        let parsed = read_env_file(&env_file).unwrap();
        assert_eq!(
            parsed.get("NVAPI_KEYS").map(String::as_str),
            Some("beta,gamma")
        );
        let _ = fs::remove_dir_all(dir);
    }
}
