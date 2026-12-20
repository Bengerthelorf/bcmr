use crate::cli::{Commands, TestMode};
use crate::core::error::BcmrError;
use crate::core::traversal;
use crate::ui::display::{print_dry_run, ActionType};
use crate::ui::runner::ProgressHandle;
use crate::ui::utils::terminal_path;

use std::path::{Path, PathBuf};
use std::time::Duration;

pub struct FileToRemove {
    pub path: PathBuf,
    pub is_dir: bool,
    pub size: u64,
    #[cfg(unix)]
    identity: (u64, u64, u32),
    #[cfg(unix)]
    mtime: (i64, i64),
    #[cfg(windows)]
    identity: same_file::Handle,
    #[cfg(not(unix))]
    modified: Option<std::time::SystemTime>,
}

impl FileToRemove {
    fn capture(path: PathBuf, metadata: &std::fs::Metadata) -> Result<Self, BcmrError> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            #[cfg(unix)]
            identity: (metadata.dev(), metadata.ino(), metadata.mode()),
            #[cfg(unix)]
            mtime: (metadata.mtime(), metadata.mtime_nsec()),
            #[cfg(windows)]
            identity: crate::core::move_file::entry_handle(&path)?,
            #[cfg(not(unix))]
            modified: metadata.modified().ok(),
            path,
            is_dir: metadata.is_dir(),
            size: if metadata.is_file() {
                metadata.len()
            } else {
                0
            },
        })
    }

    fn changed(&self) -> BcmrError {
        BcmrError::InvalidInput(format!(
            "refusing to remove '{}': entry changed after selection",
            self.path.display()
        ))
    }

    #[cfg(unix)]
    #[allow(clippy::unnecessary_cast)]
    fn remove(&self) -> Result<(), BcmrError> {
        use rustix::fs::{statat, unlinkat, AtFlags};
        let name = self.path.file_name().ok_or_else(|| self.changed())?;
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let dir = crate::core::io::open_search_directory(parent)?;
        let actual = statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(std::io::Error::from)?;
        // Deleting selected children changes directory timestamps. Always bind
        // the final lookup and unlink to the same parent directory descriptor.
        if self.identity
            != (
                actual.st_dev as u64,
                actual.st_ino as u64,
                actual.st_mode as u32,
            )
            || (!self.is_dir && self.mtime != (actual.st_mtime as i64, actual.st_mtime_nsec as i64))
        {
            return Err(self.changed());
        }
        let flags = if self.is_dir {
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        unlinkat(&dir, name, flags).map_err(std::io::Error::from)?;
        Ok(())
    }

    #[cfg(not(unix))]
    fn remove(&self) -> Result<(), BcmrError> {
        let metadata = self.path.symlink_metadata()?;
        #[cfg(windows)]
        if self.identity != crate::core::move_file::entry_handle(&self.path)? {
            return Err(self.changed());
        }
        if self.is_dir != metadata.is_dir()
            || (!self.is_dir && self.modified != metadata.modified().ok())
        {
            return Err(self.changed());
        }
        if self.is_dir {
            std::fs::remove_dir(&self.path)?;
        } else {
            std::fs::remove_file(&self.path)?;
        }
        Ok(())
    }
}

fn validate_removal_path(path: &Path) -> Result<(), BcmrError> {
    // Path::components normalizes terminal '.', so inspect the spelling before
    // any traversal. Removing one of these operands could empty its parent.
    let spelling = path.as_os_str().as_encoded_bytes();
    let last = spelling
        .rsplit(|byte| *byte == b'/' || cfg!(windows) && *byte == b'\\')
        .find(|component| !component.is_empty())
        .unwrap_or_default();
    #[cfg(windows)]
    let last = if last.len() >= 2 && last[1] == b':' {
        &last[2..]
    } else {
        last
    };
    if last == b"." || last == b".." {
        return Err(BcmrError::InvalidInput(format!(
            "Cannot remove '{}': refusing a path ending in '.' or '..'; name the directory itself",
            path.display()
        )));
    }
    #[cfg(windows)]
    if matches!(
        path.components().next(),
        Some(std::path::Component::Prefix(_))
    ) && path.components().count() == 1
    {
        return Err(BcmrError::InvalidInput(format!(
            "Cannot remove '{}': refusing an unnamed drive directory; name the directory itself",
            path.display()
        )));
    }
    if path.has_root()
        && path.components().all(|component| {
            matches!(
                component,
                std::path::Component::RootDir | std::path::Component::Prefix(_)
            )
        })
    {
        return Err(BcmrError::InvalidInput(format!(
            "Cannot remove '{}': refusing to remove a filesystem root",
            path.display()
        )));
    }
    Ok(())
}

fn removal_entry_path(path: &Path) -> PathBuf {
    if !crate::core::destination::has_trailing_separator(path) {
        return path.to_path_buf();
    }
    let Some(name) = path.file_name() else {
        return path.to_path_buf();
    };
    let entry = path.parent().unwrap_or_else(|| Path::new("")).join(name);
    // lstat("link/") follows a directory link, and can even make a dangling
    // link look missing. Unlink the selected link, never traverse its referent.
    if entry
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        entry
    } else {
        path.to_path_buf()
    }
}

fn removal_entries(
    path: &Path,
    excludes: &[regex::Regex],
) -> Result<Vec<walkdir::DirEntry>, BcmrError> {
    // filter_entry can prune directories only before their children are read.
    // Capture the selected top-down inventory, then delete children first.
    let mut entries =
        traversal::walk(path, true, false, 0, excludes).collect::<Result<Vec<_>, _>>()?;
    entries.reverse();
    Ok(entries)
}

fn check_removes_sync(
    paths: Vec<PathBuf>,
    recursive: bool,
    dir_only: bool,
    force: bool,
    excludes: Vec<regex::Regex>,
) -> std::result::Result<Vec<FileToRemove>, BcmrError> {
    let mut files_to_remove = Vec::new();
    let may_overlap = paths.len() > 1;

    for path in &paths {
        if !traversal::is_excluded(path, &excludes) {
            validate_removal_path(path)?;
        }
    }

    for path in paths {
        if traversal::is_excluded(&path, &excludes) {
            continue;
        }
        let path = removal_entry_path(&path);

        let md = match path.symlink_metadata() {
            Ok(m) => m,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && force => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(BcmrError::SourceNotFound(path.to_path_buf()));
            }
            Err(error) => return Err(error.into()),
        };

        if md.is_dir() {
            if !recursive && !dir_only {
                return Err(BcmrError::InvalidInput(format!(
                    "Cannot remove '{}': Is a directory (use -r for recursive removal)",
                    path.display()
                )));
            }

            if dir_only {
                let mut read_dir = std::fs::read_dir(&path)?;
                if read_dir.next().is_some() {
                    return Err(BcmrError::InvalidInput(format!(
                        "Cannot remove '{}': Directory not empty",
                        path.display()
                    )));
                }
                files_to_remove.push(FileToRemove::capture(path, &md)?);
                continue;
            }

            for entry in removal_entries(&path, &excludes)? {
                let metadata = entry.metadata()?;
                files_to_remove.push(FileToRemove::capture(entry.into_path(), &metadata)?);
            }
        } else {
            files_to_remove.push(FileToRemove::capture(path, &md)?);
        }
    }
    if may_overlap {
        let mut selected = std::collections::HashSet::new();
        files_to_remove.retain(|entry| selected.insert(entry.path.clone()));
    }
    Ok(files_to_remove)
}

pub async fn check_removes(
    paths: &[PathBuf],
    recursive: bool,
    cli: &Commands,
    excludes: &[regex::Regex],
) -> std::result::Result<Vec<FileToRemove>, BcmrError> {
    let paths = paths.to_vec();
    let dir_only = cli.is_dir_only();
    let force = cli.is_force();
    let excludes = excludes.to_vec();

    tokio::task::spawn_blocking(move || {
        check_removes_sync(paths, recursive, dir_only, force, excludes)
    })
    .await?
}

async fn confirm_remove(path: &Path, is_dir: bool) -> Result<bool, BcmrError> {
    use std::io::{self, IsTerminal, Write};

    if !io::stdin().is_terminal() {
        return Err(BcmrError::InvalidInput(
            "-i requires a terminal for prompts; stdin is not a TTY (use -y or -f instead)".into(),
        ));
    }

    let mut stdout = io::stdout();
    print!(
        "Remove {} '{}'? (y/N) ",
        if is_dir { "directory" } else { "file" },
        crate::ui::utils::terminal_path(path)
    );
    stdout.flush()?;
    crate::app::prompts::read_consent(true)
}

async fn report_progress(size: u64, test_mode: &TestMode, callback: &(impl Fn(u64) + Send + Sync)) {
    if size == 0 {
        return;
    }
    match test_mode {
        TestMode::Delay(ms) => {
            callback(size);
            tokio::time::sleep(Duration::from_millis(*ms)).await;
        }
        TestMode::SpeedLimit(bps) => {
            let mut remaining = size;
            while remaining > 0 {
                let chunk = remaining.min(*bps);
                callback(chunk);
                remaining -= chunk;
                if remaining > 0 {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
        TestMode::None => {
            callback(size);
        }
        #[cfg(feature = "test-support")]
        TestMode::CorruptBeforeFinalize
        | TestMode::TruncateSourceAfterSnapshot
        | TestMode::TruncateSourceAfterSnapshotDelay
        | TestMode::TruncateSourceAfterSnapshotSpeedLimit
        | TestMode::TruncateSourceAfterStageWrite
        | TestMode::CreateDestinationBeforeFinalize
        | TestMode::ReplaceDestinationBeforeFinalize
        | TestMode::ReplaceDestinationAfterResumeResolution
        | TestMode::ReplaceDestinationWithFifoAfterObservation
        | TestMode::CreateDestinationHardlinkBeforeFinalize
        | TestMode::FailSymlinkCreate
        | TestMode::FailSymlinkCommit
        | TestMode::CreateDestinationBeforeSymlinkCommit => {
            callback(size);
        }
    }
}

pub fn print_removal_plan(selection: &[FileToRemove]) -> Result<(), BcmrError> {
    for entry in selection {
        crate::core::interrupt::check()?;
        if crate::config::is_json_mode() {
            crate::ui::json::emit_path_plan(
                "remove",
                &entry.path,
                None,
                if entry.is_dir { "directory" } else { "entry" },
                (!entry.is_dir).then_some(entry.size),
            )?;
        } else {
            print_dry_run(
                ActionType::Remove,
                &crate::ui::utils::terminal_path(&entry.path),
                None,
            )?;
        }
    }
    Ok(())
}

pub async fn remove_paths(
    selection: &[FileToRemove],
    cli: &Commands,
    has_excludes: bool,
    progress: ProgressHandle,
) -> Result<(), BcmrError> {
    if cli.is_dry_run() {
        return print_removal_plan(selection);
    }
    let test_mode = cli.get_test_mode();
    let interactive = cli.is_interactive() && !cli.is_force() && !cli.is_yes() && !cli.is_dry_run();
    let verbose = cli.is_verbose() && !crate::config::is_json_mode();
    progress.set_total_items(selection.len());
    for entry in selection {
        crate::core::interrupt::check()?;
        let path = &entry.path;
        if interactive && !confirm_remove(path, entry.is_dir).await? {
            continue;
        }
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        progress.set_current_file(&name, entry.size);
        crate::core::interrupt::check()?;
        match entry.remove() {
            Ok(()) => {}
            Err(BcmrError::Io(error))
                if cli.is_force() && error.kind() == std::io::ErrorKind::NotFound =>
            {
                continue
            }
            Err(BcmrError::Io(error))
                if entry.is_dir
                    && !cli.is_dir_only()
                    && (interactive || has_excludes)
                    && error.kind() == std::io::ErrorKind::DirectoryNotEmpty =>
            {
                continue
            }
            Err(error) => return Err(error),
        }
        progress.inc_items_processed();
        if entry.size > 0 {
            report_progress(entry.size, &test_mode, &|size| progress.inc_current(size)).await;
        }
        if verbose {
            println!("removed {}", terminal_path(path.as_ref()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{check_removes_sync, validate_removal_path};
    use std::fs;

    #[test]
    fn recursive_removal_never_expands_the_confirmed_selection() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("tree");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("shown"), b"shown").unwrap();
        let plan = check_removes_sync(vec![dir.clone()], true, false, false, vec![]).unwrap();
        fs::write(dir.join("later"), b"not confirmed").unwrap();
        assert_eq!(plan.len(), 2);
        plan[0].remove().unwrap();
        assert!(plan[1].remove().is_err());
        assert_eq!(fs::read(dir.join("later")).unwrap(), b"not confirmed");
    }

    #[test]
    fn removal_rejects_replacement_after_confirmation() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("approved");
        fs::write(&path, b"before").unwrap();
        let plan = check_removes_sync(vec![path.clone()], false, false, false, vec![]).unwrap();
        fs::rename(&path, temp.path().join("original")).unwrap();
        fs::write(&path, b"racing").unwrap();
        assert!(plan[0].remove().is_err());
        assert_eq!(fs::read(path).unwrap(), b"racing");
    }

    use std::path::Path;

    #[test]
    fn removal_validation_refuses_root_and_dot_operands_without_touching_files() {
        for path in ["/", "////", ".", "..", "tree/.", "tree/.///", "tree/../"] {
            assert!(validate_removal_path(Path::new(path)).is_err(), "{path}");
        }
        #[cfg(windows)]
        for path in [
            "C:",
            "C:\\",
            "C:.",
            "C:..",
            "tree\\.\\",
            "\\\\server\\share\\",
        ] {
            assert!(validate_removal_path(Path::new(path)).is_err(), "{path}");
        }
    }

    #[test]
    fn removal_validation_allows_named_relative_and_absolute_entries() {
        for path in [
            "../named",
            "./named/",
            "tree/../named",
            "/tmp/named/",
            ".hidden",
        ] {
            assert!(validate_removal_path(Path::new(path)).is_ok(), "{path}");
        }
        #[cfg(not(windows))]
        assert!(validate_removal_path(Path::new("C:")).is_ok());
    }
}
