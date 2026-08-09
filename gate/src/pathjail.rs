use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, thiserror::Error, Serialize, Deserialize)]
#[serde(tag = "kind", content = "detail", rename_all = "kebab-case")]
pub enum JailError {
    #[error("requested path contains parent traversal")]
    ParentTraversal,
    #[error("no allowed roots were provided")]
    NoRoots,
    #[error("requested path could not be canonicalized: {0}")]
    RequestedCanonicalize(String),
    #[error("allowed root could not be canonicalized: {0}")]
    RootCanonicalize(String),
    #[error("requested path resolves outside all allowed roots: {0}")]
    OutsideRoots(String),
}

fn has_parent_traversal(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, Component::ParentDir))
}

pub fn path_within_roots(requested: &Path, roots: &[PathBuf]) -> Result<PathBuf, JailError> {
    if roots.is_empty() {
        return Err(JailError::NoRoots);
    }
    if has_parent_traversal(requested) {
        return Err(JailError::ParentTraversal);
    }
    let requested = requested
        .canonicalize()
        .map_err(|err| JailError::RequestedCanonicalize(err.to_string()))?;
    for root in roots {
        if has_parent_traversal(root) {
            return Err(JailError::ParentTraversal);
        }
        let root = root
            .canonicalize()
            .map_err(|err| JailError::RootCanonicalize(err.to_string()))?;
        if requested == root || requested.starts_with(&root) {
            return Ok(requested);
        }
    }
    Err(JailError::OutsideRoots(
        requested.to_string_lossy().into_owned(),
    ))
}
