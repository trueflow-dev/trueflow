//! Crash-safe whole-file replacement shared by every durable state file.

use anyhow::{Context, Result};
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Replaces `path` with `contents` so that readers and crash recovery see
/// either the complete old file or the complete new file, never a mix.
///
/// `before_rename` receives the temporary path once the replacement is
/// durable and before it becomes visible; tests use it to inject failures.
/// Any failure before the rename removes the temporary file and leaves
/// `path` untouched.
pub(crate) fn replace(
    path: &Path,
    contents: &[u8],
    before_rename: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let parent = parent_directory(path);
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create directory {}", parent.display()))?;
    let temporary_path = temporary_path_for(path, parent);
    let staged = stage(&temporary_path, contents)
        .and_then(|()| before_rename(&temporary_path))
        .and_then(|()| {
            fs::rename(&temporary_path, path)
                .with_context(|| format!("failed to replace {}", path.display()))
        });

    if let Err(error) = staged {
        return Err(match fs::remove_file(&temporary_path) {
            Ok(()) => error,
            Err(cleanup) if cleanup.kind() == std::io::ErrorKind::NotFound => error,
            Err(cleanup) => error.context(format!(
                "also failed to remove temporary file {}: {cleanup}",
                temporary_path.display()
            )),
        });
    }

    sync_directory(parent)
}

fn parent_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn temporary_path_for(path: &Path, parent: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();

    parent.join(format!(".{file_name}.{}.tmp", Uuid::new_v4()))
}

fn stage(temporary_path: &Path, contents: &[u8]) -> Result<()> {
    let mut temporary = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temporary_path)
        .with_context(|| format!("failed to create {}", temporary_path.display()))?;
    temporary
        .write_all(contents)
        .with_context(|| format!("failed to write {}", temporary_path.display()))?;

    temporary
        .sync_all()
        .with_context(|| format!("failed to sync {}", temporary_path.display()))
}

#[cfg(unix)]
fn sync_directory(directory: &Path) -> Result<()> {
    let handle = File::open(directory)
        .with_context(|| format!("failed to open directory {}", directory.display()))?;

    match handle.sync_all() {
        Ok(()) => Ok(()),
        // Some filesystems reject fsync on directory descriptors. The file is
        // already synced and renamed, so failing here would report an error
        // for a replacement that has in fact happened.
        Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("failed to sync directory {}", directory.display()))
        }
    }
}

#[cfg(not(unix))]
fn sync_directory(_directory: &Path) -> Result<()> {
    // std::fs exposes no portable directory fsync on Windows.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_git::temp_test_dir;
    use anyhow::anyhow;

    fn file_names(directory: &Path) -> Vec<String> {
        fs::read_dir(directory)
            .unwrap_or_else(|error| panic!("list {}: {error}", directory.display()))
            .map(|entry| {
                entry
                    .unwrap_or_else(|error| panic!("read dir entry: {error}"))
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    #[test]
    fn replace_creates_parent_and_writes_contents() {
        let directory = temp_test_dir("fs_atomic_replace").join("nested");
        let path = directory.join("state.json");

        replace(&path, b"first\n", |_| Ok(()))
            .unwrap_or_else(|error| panic!("first replace: {error}"));
        replace(&path, b"second\n", |_| Ok(()))
            .unwrap_or_else(|error| panic!("second replace: {error}"));

        assert_eq!(
            fs::read(&path).unwrap_or_else(|error| panic!("read: {error}")),
            b"second\n"
        );
        assert_eq!(file_names(&directory), vec!["state.json".to_string()]);
    }

    #[test]
    fn failed_hook_preserves_old_bytes_and_removes_temporary_file() {
        let directory = temp_test_dir("fs_atomic_hook_failure");
        let path = directory.join("state.json");
        replace(&path, b"old\n", |_| Ok(())).unwrap_or_else(|error| panic!("seed: {error}"));
        let mut staged_bytes = None;

        let result = replace(&path, b"new\n", |temporary| {
            staged_bytes = Some(fs::read(temporary)?);
            Err(anyhow!("injected pre-rename failure"))
        });

        match result {
            Err(error) => assert!(error.to_string().contains("injected pre-rename failure")),
            Ok(()) => panic!("injected failure must stop before rename"),
        }

        assert_eq!(staged_bytes.as_deref(), Some(b"new\n".as_slice()));
        assert_eq!(
            fs::read(&path).unwrap_or_else(|error| panic!("read: {error}")),
            b"old\n"
        );
        assert_eq!(file_names(&directory), vec!["state.json".to_string()]);
    }
}
