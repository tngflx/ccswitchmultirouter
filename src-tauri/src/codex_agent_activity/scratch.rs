use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use crate::file_revision::FileIdentity;

use super::store::{self, ScratchOutcome};

const SCRATCH_ENV: &str = "CCSWITCH_SCRATCH_DIR";
const MAX_SCRATCH_ENTRIES: usize = 100_000;
const MAX_SCRATCH_BYTES: u64 = 64 * 1024 * 1024 * 1024;

struct OwnedScratch {
    root: PathBuf,
    path: PathBuf,
    opened: File,
    identity: FileIdentity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ScratchCleanup {
    pub outcome: ScratchOutcome,
    pub bytes_observed: Option<u64>,
    pub bytes_removed: Option<u64>,
}

impl OwnedScratch {
    fn create(base: &Path) -> io::Result<Self> {
        let root = fs::canonicalize(base)?;
        let dir = tempfile::Builder::new()
            .prefix("ccswitch-agent-")
            .tempdir_in(base)?;
        let opened = open_directory(dir.path())?;
        let identity = identify(&opened)?;
        let path = dir.keep();
        Ok(Self {
            root,
            path,
            opened,
            identity,
        })
    }

    fn finish(self) -> ScratchCleanup {
        let Self {
            root,
            path,
            opened,
            identity,
        } = self;
        if path
            .parent()
            .and_then(|parent| fs::canonicalize(parent).ok())
            .as_ref()
            != Some(&root)
        {
            return ScratchCleanup::failed();
        }

        match open_directory(&path) {
            Err(error) if error.kind() == ErrorKind::NotFound => return ScratchCleanup::absent(),
            Ok(current) if identify(&current).is_ok_and(|found| found == identity) => {}
            _ => return ScratchCleanup::failed(),
        }
        let bytes_observed = directory_bytes(&path).ok();
        // The foreground command has returned. Keep the original directory's
        // handle alive through identification so a replacement cannot reuse its ID.
        drop(opened);
        if fs::remove_dir_all(&path).is_ok()
            && fs::symlink_metadata(&path).is_err_and(|error| error.kind() == ErrorKind::NotFound)
        {
            ScratchCleanup {
                outcome: ScratchOutcome::Removed,
                bytes_observed,
                bytes_removed: bytes_observed,
            }
        } else {
            ScratchCleanup::failed()
        }
    }
}

impl ScratchCleanup {
    fn absent() -> Self {
        Self {
            outcome: ScratchOutcome::AlreadyAbsent,
            bytes_observed: None,
            bytes_removed: None,
        }
    }

    fn failed() -> Self {
        Self {
            outcome: ScratchOutcome::Failed,
            bytes_observed: None,
            bytes_removed: None,
        }
    }
}

fn directory_bytes(path: &Path) -> io::Result<u64> {
    fn walk(path: &Path, entries: &mut usize) -> io::Result<u64> {
        *entries = entries.saturating_add(1);
        if *entries > MAX_SCRATCH_ENTRIES {
            return Err(io::Error::other(
                "Scratch directory byte scan exceeded its entry bound.",
            ));
        }
        let metadata = fs::symlink_metadata(path)?;
        if metadata.file_type().is_symlink() {
            return Ok(0);
        }
        if metadata.is_file() {
            return Ok(metadata.len());
        }
        if !metadata.is_dir() {
            return Ok(0);
        }
        let mut total = 0u64;
        for entry in fs::read_dir(path)? {
            total = total
                .checked_add(walk(&entry?.path(), entries)?)
                .ok_or_else(|| io::Error::other("Scratch directory byte scan overflowed."))?;
            if total > MAX_SCRATCH_BYTES {
                return Err(io::Error::other(
                    "Scratch directory byte scan exceeded its byte bound.",
                ));
            }
        }
        Ok(total)
    }

    let mut entries = 0;
    walk(path, &mut entries)
}

fn open_directory(path: &Path) -> io::Result<File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        options.custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other("Scratch path changed to a reparse point."));
        }
    }
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(io::Error::other("Scratch path is no longer a directory."));
    }
    Ok(file)
}

fn identify(directory: &File) -> io::Result<FileIdentity> {
    FileIdentity::from_file(directory, &directory.metadata()?)
        .ok_or_else(|| io::Error::other("Could not verify the scratch directory's identity."))
}

fn run_command(
    program: OsString,
    args: impl Iterator<Item = OsString>,
    path: &Path,
) -> io::Result<ExitStatus> {
    let mut command = Command::new(program);
    command.args(args).env(SCRATCH_ENV, path);
    for env in ["TEMP", "TMP", "TMPDIR"] {
        command.env(env, path);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command.status()
}

pub(super) fn run(
    database: Result<PathBuf, String>,
    program: OsString,
    args: impl Iterator<Item = OsString>,
) -> i32 {
    if std::env::var_os(SCRATCH_ENV).is_some() {
        eprintln!("Use the existing CCSWITCH_SCRATCH_DIR for this command.");
        return 2;
    }

    let scratch = match OwnedScratch::create(&std::env::temp_dir()) {
        Ok(scratch) => scratch,
        Err(error) => {
            eprintln!("Could not create an owned scratch directory ({error}).");
            return 1;
        }
    };
    let path = scratch.path.clone();
    let id = uuid::Uuid::new_v4().to_string();
    let receipt = database.and_then(|database| {
        store::begin_scratch(&database, &id, chrono::Utc::now().timestamp())?;
        Ok(database)
    });
    let result = run_command(program, args, &path);
    let cleanup = scratch.finish();
    if receipt
        .and_then(|database| {
            store::finish_scratch(&database, &id, chrono::Utc::now().timestamp(), cleanup)
        })
        .is_err()
    {
        eprintln!("CCSwitchMulti could not save the scratch cleanup receipt.");
    }
    let description = match cleanup.outcome {
        ScratchOutcome::Removed => "removed",
        ScratchOutcome::AlreadyAbsent => "already absent",
        ScratchOutcome::Failed => "cleanup could not be verified",
    };
    eprintln!("Managed scratch {} ({description}).", path.display());
    match result {
        Ok(status) if !status.success() => status.code().unwrap_or(1),
        Ok(_) => i32::from(cleanup.outcome == ScratchOutcome::Failed),
        Err(error) => {
            eprintln!("Could not run the requested command ({error}).");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_only_owned_scratch_with_files_and_keeps_sibling() {
        let temp = tempfile::tempdir().unwrap();
        let unrelated = temp.path().join("other-run.txt");
        fs::write(&unrelated, "preserve").unwrap();
        let owned = OwnedScratch::create(temp.path()).unwrap();
        let path = owned.path.clone();
        fs::write(path.join("fixture"), "data").unwrap();
        fs::create_dir(path.join("nested")).unwrap();
        fs::write(path.join("nested").join("more"), "12345").unwrap();
        let cleanup = owned.finish();
        assert_eq!(cleanup.outcome, ScratchOutcome::Removed);
        assert_eq!(cleanup.bytes_observed, Some(9));
        assert_eq!(cleanup.bytes_removed, Some(9));
        assert!(!path.exists());
        assert!(unrelated.is_file());
    }

    #[test]
    fn refuses_to_remove_replacement_directory() {
        let temp = tempfile::tempdir().unwrap();
        let owned = OwnedScratch::create(temp.path()).unwrap();
        let path = owned.path.clone();
        fs::rename(&path, temp.path().join("moved")).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("preserve"), "not owned").unwrap();
        assert_eq!(owned.finish().outcome, ScratchOutcome::Failed);
        assert!(path.join("preserve").exists());
    }

    #[test]
    fn an_already_missing_directory_is_not_a_removal() {
        let temp = tempfile::tempdir().unwrap();
        let owned = OwnedScratch::create(temp.path()).unwrap();
        fs::rename(&owned.path, temp.path().join("moved")).unwrap();
        assert_eq!(owned.finish().outcome, ScratchOutcome::AlreadyAbsent);
    }

    #[test]
    fn process_spawn_failure_still_finishes_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let owned = OwnedScratch::create(temp.path()).unwrap();
        let path = owned.path.clone();
        assert!(run_command(
            temp.path().join("missing").into_os_string(),
            std::iter::empty(),
            &path
        )
        .is_err());
        assert_eq!(owned.finish().outcome, ScratchOutcome::Removed);
        assert!(!path.exists());
    }
}
