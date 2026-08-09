use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path};

#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathDigest {
    pub content_bytes: u64,
    pub sha256: String,
}

pub fn digest_path(path: &Path) -> io::Result<PathDigest> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Err(io::Error::other(format!(
            "cannot digest symlink archive artifact {}",
            path.display()
        )));
    }
    if metadata.is_file() {
        return digest_file(path);
    }
    if metadata.is_dir() {
        return digest_tree(path);
    }
    Err(io::Error::other(format!(
        "cannot digest unsupported archive artifact {}",
        path.display()
    )))
}

fn digest_file(path: &Path) -> io::Result<PathDigest> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut content_bytes = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        content_bytes = content_bytes.saturating_add(read as u64);
        hasher.update(&buffer[..read]);
    }
    Ok(PathDigest {
        content_bytes,
        sha256: format!("{:x}", hasher.finalize()),
    })
}

fn digest_tree(root: &Path) -> io::Result<PathDigest> {
    let mut hasher = Sha256::new();
    hasher.update(b"webai-archive-tree-sha256-v1\0");
    let mut content_bytes = 0_u64;
    digest_tree_dir(root, root, &mut hasher, &mut content_bytes)?;
    Ok(PathDigest {
        content_bytes,
        sha256: format!("{:x}", hasher.finalize()),
    })
}

fn digest_tree_dir(
    root: &Path,
    directory: &Path,
    hasher: &mut Sha256,
    content_bytes: &mut u64,
) -> io::Result<()> {
    let mut entries = fs::read_dir(directory)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            hasher.update(b"D");
            hash_relative_path(hasher, root, &path)?;
            digest_tree_dir(root, &path, hasher, content_bytes)?;
        } else if metadata.is_file() {
            hasher.update(b"F");
            hash_relative_path(hasher, root, &path)?;
            hasher.update(metadata.len().to_be_bytes());
            let mut file = File::open(&path)?;
            let mut buffer = [0_u8; 64 * 1024];
            loop {
                let read = file.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                *content_bytes = content_bytes.saturating_add(read as u64);
                hasher.update(&buffer[..read]);
            }
        } else {
            return Err(io::Error::other(format!(
                "cannot digest unsupported tree entry {}",
                path.display()
            )));
        }
    }
    Ok(())
}

fn hash_relative_path(hasher: &mut Sha256, root: &Path, path: &Path) -> io::Result<()> {
    let relative = path.strip_prefix(root).map_err(|_| {
        io::Error::other(format!(
            "archive tree entry escaped root: {}",
            path.display()
        ))
    })?;
    for component in relative.components() {
        let Component::Normal(component) = component else {
            return Err(io::Error::other(format!(
                "archive tree contains unsafe path {}",
                path.display()
            )));
        };
        let bytes = os_str_bytes(component);
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(bytes.as_ref());
    }
    hasher.update(0_u64.to_be_bytes());
    Ok(())
}

#[cfg(unix)]
fn os_str_bytes(value: &OsStr) -> std::borrow::Cow<'_, [u8]> {
    std::borrow::Cow::Borrowed(value.as_bytes())
}

#[cfg(not(unix))]
fn os_str_bytes(value: &OsStr) -> std::borrow::Cow<'_, [u8]> {
    std::borrow::Cow::Owned(value.to_string_lossy().as_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn file_and_tree_digest_detect_same_size_content_and_path_changes() {
        let root = std::env::temp_dir().join(format!(
            "webai-archive-digest-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("tree/sub")).unwrap();
        fs::write(root.join("file.bin"), b"abcd").unwrap();
        fs::write(root.join("tree/sub/value.bin"), b"abcd").unwrap();
        let file_before = digest_path(&root.join("file.bin")).unwrap();
        let tree_before = digest_path(&root.join("tree")).unwrap();

        fs::write(root.join("file.bin"), b"wxyz").unwrap();
        fs::write(root.join("tree/sub/value.bin"), b"wxyz").unwrap();
        let file_after = digest_path(&root.join("file.bin")).unwrap();
        let tree_after = digest_path(&root.join("tree")).unwrap();
        assert_eq!(file_before.content_bytes, file_after.content_bytes);
        assert_eq!(tree_before.content_bytes, tree_after.content_bytes);
        assert_ne!(file_before.sha256, file_after.sha256);
        assert_ne!(tree_before.sha256, tree_after.sha256);

        fs::rename(
            root.join("tree/sub/value.bin"),
            root.join("tree/sub/renamed.bin"),
        )
        .unwrap();
        let renamed = digest_path(&root.join("tree")).unwrap();
        assert_ne!(tree_after.sha256, renamed.sha256);
        fs::remove_dir_all(root).unwrap();
    }
}
