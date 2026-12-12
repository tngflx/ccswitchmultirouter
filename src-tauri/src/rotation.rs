//! Shared bounded log rotation for append-only diagnostic files.
//!
//! Each log owns its file name and retention policy, but the rename chain is
//! identical: shift `.1` to `.2`, the live file to `.1`, and drop the oldest
//! backup. Keeping that chain here prevents each journal from growing its own
//! subtly different rotation loop.

use std::path::{Path, PathBuf};

/// `crash.log` / `codex-router.log` style backup: append `.N` to the full name.
pub(crate) fn suffixed_backup_path(path: &Path, index: usize) -> PathBuf {
    let mut rotated = path.as_os_str().to_os_string();
    rotated.push(format!(".{index}"));
    PathBuf::from(rotated)
}

/// `proxy-errors.jsonl` style backup: insert `.N` before the extension.
pub(crate) fn jsonl_backup_path(path: &Path, index: usize) -> PathBuf {
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("log");
    let name = match path.extension().and_then(|value| value.to_str()) {
        Some(extension) => format!("{stem}.{index}.{extension}"),
        None => format!("{stem}.{index}"),
    };
    path.with_file_name(name)
}

/// Shift the live file into the bounded backup chain.
pub(crate) fn rotate_with_backups(
    path: &Path,
    max_backups: usize,
    backup_path: impl Fn(&Path, usize) -> PathBuf,
) -> std::io::Result<()> {
    for index in (1..=max_backups).rev() {
        let source = if index == 1 {
            path.to_path_buf()
        } else {
            backup_path(path, index - 1)
        };
        if !source.exists() {
            continue;
        }
        let destination = backup_path(path, index);
        if destination.exists() {
            std::fs::remove_file(&destination)?;
        }
        std::fs::rename(source, destination)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_keeps_the_newest_backup_and_drops_the_oldest() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("events.log");
        std::fs::write(&path, "live").unwrap();
        std::fs::write(suffixed_backup_path(&path, 1), "older").unwrap();
        std::fs::write(suffixed_backup_path(&path, 2), "oldest").unwrap();

        rotate_with_backups(&path, 2, suffixed_backup_path).unwrap();

        assert!(!path.exists(), "rotation moves the live file into .1");
        assert_eq!(
            std::fs::read_to_string(suffixed_backup_path(&path, 1)).unwrap(),
            "live"
        );
        assert_eq!(
            std::fs::read_to_string(suffixed_backup_path(&path, 2)).unwrap(),
            "older"
        );
    }

    #[test]
    fn jsonl_backups_keep_the_extension_after_the_index() {
        let path = Path::new("C:\\logs\\proxy-errors.jsonl");
        assert_eq!(
            jsonl_backup_path(path, 2),
            PathBuf::from("C:\\logs\\proxy-errors.2.jsonl")
        );
    }
}
