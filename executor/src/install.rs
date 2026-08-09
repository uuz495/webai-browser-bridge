use crate::http::HelperError;
use serde_json::json;
use std::fs::{self, File, OpenOptions};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

fn install_error() -> HelperError {
    HelperError::new("install failed", "install-error")
}

pub fn atomic_install(src: &Path, dst: &Path) -> Result<(), HelperError> {
    let parent = dst.parent().ok_or_else(install_error)?;
    fs::create_dir_all(parent).map_err(|_| install_error())?;

    let (temp, mut temp_file) = {
        let mut opened = None;
        for attempt in 0..8_u128 {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
                .saturating_add(attempt);
            let temp = parent.join(format!(
                ".webai-implement.install.{}.{}.tmp",
                std::process::id(),
                nanos
            ));
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(0o700);
            match options.open(&temp) {
                Ok(file) => {
                    opened = Some((temp, file));
                    break;
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(_) => return Err(install_error()),
            }
        }
        opened.ok_or_else(install_error)?
    };

    let result = (|| {
        io::copy(
            &mut File::open(src).map_err(|_| install_error())?,
            &mut temp_file,
        )
        .map_err(|_| install_error())?;
        io::Write::flush(&mut temp_file).map_err(|_| install_error())?;
        temp_file.sync_all().map_err(|_| install_error())?;
        drop(temp_file);
        #[cfg(unix)]
        fs::set_permissions(&temp, fs::Permissions::from_mode(0o755))
            .map_err(|_| install_error())?;
        replace_file(&temp, dst).map_err(|_| install_error())?;
        Ok(())
    })();

    if let Err(err) = result {
        let _ = fs::remove_file(&temp);
        return Err(err);
    }

    #[cfg(unix)]
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(unix)]
fn replace_file(src: &Path, dst: &Path) -> io::Result<()> {
    fs::rename(src, dst)
}

#[cfg(windows)]
fn replace_file(src: &Path, dst: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    let src_wide: Vec<u16> = src.as_os_str().encode_wide().chain(Some(0)).collect();
    let dst_wide: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
    let result = unsafe {
        MoveFileExW(
            src_wide.as_ptr(),
            dst_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub fn run_self_install(args: &[String]) -> i32 {
    let mut dest = None;
    let mut index = 0;
    while index < args.len() {
        if args[index] == "--dest" {
            dest = args.get(index + 1).cloned();
            index += 2;
        } else {
            index += 1;
        }
    }

    let Some(dest) = dest.filter(|value| !value.is_empty()) else {
        println!(
            "{}",
            json!({
                "status": "error",
                "error_kind": "bad-args",
                "error_message": "missing required --dest",
            })
        );
        return 2;
    };

    let src = match std::env::current_exe().map_err(|_| install_error()) {
        Ok(src) => src,
        Err(err) => {
            println!(
                "{}",
                json!({
                    "status": "error",
                    "error_kind": err.kind,
                    "error_message": err.message,
                })
            );
            return 2;
        }
    };

    match atomic_install(&src, Path::new(&dest)) {
        Ok(()) => {
            println!("{}", json!({"status": "installed", "dest": dest}));
            0
        }
        Err(err) => {
            println!(
                "{}",
                json!({
                    "status": "error",
                    "error_kind": err.kind,
                    "error_message": err.message,
                })
            );
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn unique_dir(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "webai-install-test-{}-{}-{}",
            name,
            std::process::id(),
            nanos
        ))
    }

    fn write_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        let mut file = File::create(path).expect("create file");
        file.write_all(bytes).expect("write file");
    }

    fn cleanup(path: &Path) {
        let _ = fs::remove_dir_all(path);
    }

    fn dotfiles(path: &Path) -> Vec<String> {
        fs::read_dir(path)
            .expect("read dir")
            .filter_map(|entry| {
                let entry = entry.expect("entry");
                let name = entry.file_name().to_string_lossy().to_string();
                name.starts_with(".webai-implement.install.")
                    .then_some(name)
            })
            .collect()
    }

    #[test]
    fn atomic_install_into_empty_dir_sets_mode_and_bytes() {
        let dir = unique_dir("empty");
        let src = dir.join("src-bin");
        let dst = dir.join("bin/webai-implement");
        write_file(&src, b"new-bytes");

        atomic_install(&src, &dst).expect("install");

        assert_eq!(fs::read(&dst).expect("read dst"), b"new-bytes");
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&dst).expect("metadata").permissions().mode() & 0o777,
            0o755
        );
        assert!(!fs::symlink_metadata(&dst)
            .expect("symlink metadata")
            .file_type()
            .is_symlink());
        cleanup(&dir);
    }

    #[test]
    fn atomic_install_overwrites_existing_dst() {
        let dir = unique_dir("overwrite");
        let src = dir.join("src-bin");
        let dst = dir.join("webai-implement");
        write_file(&src, b"replacement");
        write_file(&dst, b"old");

        atomic_install(&src, &dst).expect("install");

        assert_eq!(fs::read(&dst).expect("read dst"), b"replacement");
        cleanup(&dir);
    }

    #[test]
    fn atomic_install_creates_missing_parent_dir() {
        let dir = unique_dir("parents");
        let src = dir.join("src-bin");
        let dst = dir.join("missing/parent/webai-implement");
        write_file(&src, b"bytes");

        atomic_install(&src, &dst).expect("install");

        assert_eq!(fs::read(&dst).expect("read dst"), b"bytes");
        cleanup(&dir);
    }

    #[test]
    fn atomic_install_success_leaves_no_temp_dotfile() {
        let dir = unique_dir("no-temp");
        let src = dir.join("src-bin");
        let dst = dir.join("webai-implement");
        write_file(&src, b"bytes");

        atomic_install(&src, &dst).expect("install");

        assert!(dotfiles(&dir).is_empty());
        cleanup(&dir);
    }

    #[test]
    fn atomic_install_missing_src_is_sanitized_and_preserves_dst() {
        let dir = unique_dir("missing-src");
        let src = dir.join("missing-src");
        let dst = dir.join("webai-implement");
        write_file(&dst, b"old");

        let err = atomic_install(&src, &dst).unwrap_err();

        assert_eq!(err.kind, "install-error");
        assert_eq!(err.message, "install failed");
        for needle in ["/Users", "target/release", "codexcli"] {
            assert!(!err.message.contains(needle));
        }
        assert_eq!(fs::read(&dst).expect("read dst"), b"old");
        cleanup(&dir);
    }

    #[test]
    fn run_self_install_requires_dest() {
        assert_eq!(run_self_install(&[]), 2);
    }

    #[test]
    fn run_self_install_installs_current_exe() {
        let dir = unique_dir("self-install");
        let dst = dir.join("webai-implement");
        let args = vec!["--dest".to_string(), dst.to_string_lossy().to_string()];

        assert_eq!(run_self_install(&args), 0);

        assert!(dst.exists());
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&dst).expect("metadata").permissions().mode() & 0o777,
            0o755
        );
        let dest = dst.to_string_lossy().to_string();
        let ack = json!({"status": "installed", "dest": dest}).to_string();
        let current_exe = std::env::current_exe().expect("current exe");
        let current_exe = current_exe.to_string_lossy();
        assert!(!ack.contains(current_exe.as_ref()));
        cleanup(&dir);
    }
}
