use crate::core::error::BcmrError;
use std::io;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct FileFingerprint {
    pub(crate) len: u64,
    pub(crate) modified: Option<std::time::SystemTime>,
    pub(crate) kind: u8,
    readonly: bool,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    pub(crate) mode: u32,
    #[cfg(unix)]
    mtime_seconds: i64,
    #[cfg(unix)]
    mtime_nanoseconds: i64,
    #[cfg(unix)]
    ctime_seconds: i64,
    #[cfg(unix)]
    ctime_nanoseconds: i64,
    #[cfg(windows)]
    creation_time: u64,
    #[cfg(windows)]
    attributes: u32,
}

impl FileFingerprint {
    pub(crate) fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        let file_type = metadata.file_type();
        let kind = if file_type.is_file() {
            1
        } else if file_type.is_dir() {
            2
        } else if file_type.is_symlink() {
            3
        } else {
            4
        };

        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(windows)]
        use std::os::windows::fs::MetadataExt;

        Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            kind,
            readonly: metadata.permissions().readonly(),
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
            #[cfg(unix)]
            mode: metadata.mode(),
            #[cfg(unix)]
            mtime_seconds: metadata.mtime(),
            #[cfg(unix)]
            mtime_nanoseconds: metadata.mtime_nsec(),
            #[cfg(unix)]
            ctime_seconds: metadata.ctime(),
            #[cfg(unix)]
            ctime_nanoseconds: metadata.ctime_nsec(),
            #[cfg(windows)]
            creation_time: metadata.creation_time(),
            #[cfg(windows)]
            attributes: metadata.file_attributes(),
        }
    }
}

pub(crate) fn open_regular_source(path: &Path) -> io::Result<(std::fs::File, std::fs::Metadata)> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("expected a regular source file: '{}'", path.display()),
        ));
    }
    Ok((file, metadata))
}

pub(crate) async fn open_upload_source(
    path: &Path,
    size: u64,
) -> Result<(tokio::fs::File, FileFingerprint), BcmrError> {
    let source = path.to_owned();
    let (file, metadata) =
        tokio::task::spawn_blocking(move || open_regular_source(&source)).await??;
    if metadata.len() != size {
        return Err(BcmrError::SourceChanged(path.to_owned()));
    }
    Ok((
        tokio::fs::File::from_std(file),
        FileFingerprint::from_metadata(&metadata),
    ))
}

pub(crate) async fn confirm_upload_source(
    path: &Path,
    snapshot: &FileFingerprint,
) -> Result<(), BcmrError> {
    match tokio::fs::metadata(path).await {
        Ok(metadata) if FileFingerprint::from_metadata(&metadata) == *snapshot => Ok(()),
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Err(BcmrError::SourceChanged(path.to_owned())),
    }
}

/// Bind lookup and deletion to the same directory. Search permission
/// suffices on platforms with a path-only open operation.
#[cfg(unix)]
pub(crate) fn open_search_directory(path: &Path) -> io::Result<std::fs::File> {
    use rustix::fs::{open, Mode, OFlags};
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    let access = OFlags::PATH;
    #[cfg(target_os = "macos")]
    let access = OFlags::from_bits_retain(libc::O_SEARCH as _);
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "macos"
    )))]
    let access = OFlags::RDONLY;
    Ok(open(
        path,
        access | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

#[cfg(windows)]
pub(crate) fn windows_link_count(file: &std::fs::File) -> io::Result<u64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };

    let mut information = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::zeroed();
    let result = unsafe {
        GetFileInformationByHandle(file.as_raw_handle() as HANDLE, information.as_mut_ptr())
    };
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    let information = unsafe { information.assume_init() };
    Ok(information.nNumberOfLinks as u64)
}

/// Create a private directory for local state, or check an existing one.
/// Never chmod a pre-existing path or accept a symlink as its final component.
pub(crate) fn state_dir(dir: &Path, create: bool) -> io::Result<()> {
    if create {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(dir)?;
    }
    let meta = dir.symlink_metadata()?;
    if !meta.is_dir() {
        return Err(io::Error::other(format!(
            "expected a real state directory at '{}'",
            dir.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("state directory '{}' must be owned by the current user and not writable by others",dir.display()),
            ));
        }
    }
    Ok(())
}

/// Check both the directory entry and opened object. Never block opening a
/// FIFO, including one substituted between the two checks.
pub(crate) fn open_regular(path: &Path) -> io::Result<std::fs::File> {
    open_regular_with(path, std::fs::OpenOptions::new())
}

pub(crate) fn open_regular_for_touch(path: &Path) -> io::Result<std::fs::File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_GENERIC_READ, FILE_WRITE_ATTRIBUTES};
        let mut options = std::fs::OpenOptions::new();
        options.access_mode(FILE_GENERIC_READ | FILE_WRITE_ATTRIBUTES);
        match open_regular_with(path, options) {
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
            result => return result,
        }
    }
    open_regular(path)
}

fn open_regular_with(path: &Path, mut options: std::fs::OpenOptions) -> io::Result<std::fs::File> {
    if !path.symlink_metadata()?.is_file() {
        return Err(io::Error::other("expected a regular state file"));
    }
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular state file"));
    }
    Ok(file)
}

/// Check that the name still refers to the state file whose contents were
/// inspected. Call only inside a previously validated state directory.
pub(crate) fn remove_observed(path: &Path, file: std::fs::File) -> io::Result<()> {
    let expected = same_file::Handle::from_file(file)?;
    let current = same_file::Handle::from_file(open_regular(path)?)?;
    if current != expected {
        return Err(io::Error::other("state file changed during cleanup"));
    }
    std::fs::remove_file(path)
}

/// macOS `fsync()` only reaches the drive cache; `F_FULLFSYNC` forces a
/// controller-level flush.
#[cfg(target_os = "macos")]
pub fn durable_sync(file: &std::fs::File) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let ret = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(target_os = "macos"))]
pub fn durable_sync(file: &std::fs::File) -> io::Result<()> {
    // Transfer publication may apply permissions and extended attributes to
    // the staging inode. `sync_data` is allowed to omit that metadata.
    file.sync_all()
}

pub async fn durable_sync_async(file: &tokio::fs::File) -> io::Result<()> {
    let std_file = file.try_clone().await?.into_std().await;
    tokio::task::spawn_blocking(move || durable_sync(&std_file))
        .await
        .map_err(io::Error::other)?
}

#[cfg(unix)]
fn sync_progress_directory_with<SyncFn>(directory: &std::fs::File, sync: SyncFn) -> io::Result<()>
where
    SyncFn: FnOnce(&std::fs::File) -> io::Result<()>,
{
    match sync(directory) {
        Ok(()) => Ok(()),
        Err(error)
            if error.raw_os_error().is_some_and(|errno| {
                [libc::EINVAL, libc::ENOTSUP, libc::EOPNOTSUPP].contains(&errno)
            }) =>
        {
            // Losing the directory-entry flush can lose only resume progress:
            // restart revalidates every published source/destination block.
            Ok(())
        }
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn sync_directory_strict_with<SyncFn>(directory: &std::fs::File, sync: SyncFn) -> io::Result<()>
where
    SyncFn: FnOnce(&std::fs::File) -> io::Result<()>,
{
    sync(directory)
}

#[cfg(unix)]
pub(crate) fn durable_sync_directory_handle_strict(directory: &std::fs::File) -> io::Result<()> {
    sync_directory_strict_with(directory, std::fs::File::sync_all)
}

#[cfg(unix)]
pub fn durable_sync_dir(dir: &Path) -> io::Result<()> {
    let directory = std::fs::File::open(dir)?;
    sync_progress_directory_with(&directory, std::fs::File::sync_all)
}

#[cfg(not(unix))]
pub fn durable_sync_dir(_dir: &Path) -> io::Result<()> {
    // std::fs cannot open directory handles on Windows. The session file
    // itself is already flushed before rename; directory flushing remains
    // best-effort on that platform.
    Ok(())
}

#[cfg(unix)]
fn resolve_existing_directory_prefix(path: &Path) -> io::Result<PathBuf> {
    let mut existing = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut missing = Vec::new();

    loop {
        match std::fs::symlink_metadata(&existing) {
            Ok(_) => {
                // Resolve every symlink in the existing prefix before any
                // mutation. The creation loop below then operates only on
                // this canonical path and never re-traverses the link.
                let mut resolved = existing.canonicalize()?;
                for component in missing.into_iter().rev() {
                    resolved.push(component);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let Some(component) = existing.file_name() else {
                    return Err(error);
                };
                missing.push(component.to_os_string());
                if !existing.pop() {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(unix)]
pub fn create_dir_all_durable(path: &Path) -> io::Result<()> {
    let path = resolve_existing_directory_prefix(path)?;
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        if current.as_os_str().is_empty() {
            continue;
        }

        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_dir() && !metadata.file_type().is_symlink() => {
                continue;
            }
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "durable directory path '{}' contains a non-directory component",
                        current.display()
                    ),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }

        match std::fs::create_dir(&current) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let metadata = std::fs::symlink_metadata(&current)?;
                if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "durable directory path '{}' was replaced during creation",
                            current.display()
                        ),
                    ));
                }
            }
            Err(error) => return Err(error),
        }

        let created = std::fs::File::open(&current)?;
        durable_sync_directory_handle_strict(&created)?;
        let parent = current
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let parent = std::fs::File::open(parent)?;
        durable_sync_directory_handle_strict(&parent)?;
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn create_dir_all_durable(_path: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "durable recursive directory creation is not implemented on this platform",
    ))
}

pub async fn create_dir_all_durable_async(path: &Path) -> io::Result<()> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || create_dir_all_durable(&path))
        .await
        .map_err(io::Error::other)?
}

#[allow(dead_code)] // Best-effort public API for library callers.
pub fn fsync_dir(dir: &Path) {
    let _ = durable_sync_dir(dir);
}

#[allow(dead_code)] // Best-effort public API for library callers.
pub async fn fsync_dir_async(dir: &Path) {
    let dir = dir.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || fsync_dir(&dir)).await;
}

#[cfg(unix)]
pub fn get_inode(path: &Path) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(path.metadata()?.ino())
}

#[cfg(not(unix))]
pub fn get_inode(_path: &Path) -> io::Result<u64> {
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn test_durable_sync_on_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.bin");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(b"hello").unwrap();
        durable_sync(&f).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn directory_sync_helper_accepts_success() {
        let dir = tempfile::tempdir().unwrap();
        let directory = std::fs::File::open(dir.path()).unwrap();
        let called = std::cell::Cell::new(false);

        sync_progress_directory_with(&directory, |_| {
            called.set(true);
            Ok(())
        })
        .unwrap();

        assert!(called.get(), "the injected directory sync must be called");
    }

    #[cfg(unix)]
    #[test]
    fn directory_sync_helper_downgrades_only_unsupported_errno() {
        let dir = tempfile::tempdir().unwrap();
        let directory = std::fs::File::open(dir.path()).unwrap();

        for errno in [libc::EINVAL, libc::ENOTSUP, libc::EOPNOTSUPP] {
            sync_progress_directory_with(&directory, |_| Err(io::Error::from_raw_os_error(errno)))
                .expect("unsupported directory fsync is a safe progress-only downgrade");
        }
    }

    #[cfg(unix)]
    #[test]
    fn directory_sync_helper_propagates_genuine_storage_errors() {
        let dir = tempfile::tempdir().unwrap();
        let directory = std::fs::File::open(dir.path()).unwrap();

        for errno in [libc::EIO, libc::ENOSPC, libc::EROFS, libc::EACCES] {
            let error = sync_progress_directory_with(&directory, |_| {
                Err(io::Error::from_raw_os_error(errno))
            })
            .expect_err("genuine directory sync failures must remain visible");
            assert_eq!(error.raw_os_error(), Some(errno));
        }
    }

    #[cfg(unix)]
    #[test]
    fn strict_directory_sync_never_downgrades_unsupported_errno() {
        let dir = tempfile::tempdir().unwrap();
        let directory = std::fs::File::open(dir.path()).unwrap();

        for errno in [libc::EINVAL, libc::ENOTSUP, libc::EOPNOTSUPP] {
            let error = sync_directory_strict_with(&directory, |_| {
                Err(io::Error::from_raw_os_error(errno))
            })
            .expect_err("a requested durable namespace publish must fail closed");
            assert_eq!(error.raw_os_error(), Some(errno));
        }
    }

    #[test]
    fn test_fsync_dir_on_valid_dir() {
        let dir = tempfile::tempdir().unwrap();
        durable_sync_dir(dir.path()).unwrap();
    }

    #[test]
    fn test_fsync_dir_on_nonexistent() {
        fsync_dir(Path::new("/nonexistent/dir/abc"));
    }

    #[cfg(unix)]
    #[test]
    fn durable_recursive_creation_builds_the_complete_path() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("one").join("two").join("three");

        create_dir_all_durable(&nested).unwrap();

        assert!(nested.is_dir());
        create_dir_all_durable(&nested).expect("an existing durable path is idempotent");
    }

    #[cfg(unix)]
    #[test]
    fn durable_recursive_creation_supports_an_existing_symlink_prefix() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let link = dir.path().join("link");
        symlink(&outside, &link).unwrap();

        create_dir_all_durable(&link.join("child"))
            .expect("a pre-existing symlinked directory prefix should resolve once");
        assert!(outside.join("child").is_dir());
        assert!(
            link.symlink_metadata().unwrap().file_type().is_symlink(),
            "resolving the existing prefix must not replace the link itself"
        );
    }

    #[cfg(unix)]
    #[test]
    fn durable_recursive_creation_rejects_a_broken_symlink_prefix() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let link = dir.path().join("link");
        symlink(&missing, &link).unwrap();

        let error = create_dir_all_durable(&link.join("child"))
            .expect_err("a broken existing prefix cannot be resolved safely");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!missing.exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_get_inode_returns_nonzero() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inode_test.bin");
        std::fs::write(&path, b"data").unwrap();
        let inode = get_inode(&path).unwrap();
        assert!(inode > 0);
    }

    #[cfg(unix)]
    #[test]
    fn test_get_inode_different_files() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.bin");
        let b = dir.path().join("b.bin");
        std::fs::write(&a, b"aaa").unwrap();
        std::fs::write(&b, b"bbb").unwrap();
        let ia = get_inode(&a).unwrap();
        let ib = get_inode(&b).unwrap();
        assert_ne!(ia, ib);
    }

    #[cfg(unix)]
    #[test]
    fn test_get_inode_nonexistent() {
        assert!(get_inode(Path::new("/nonexistent/file")).is_err());
    }
}
