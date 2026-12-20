use crate::cli::Commands;
use crate::core::error::BcmrError;
use std::fs::{self, Permissions};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

pub(super) struct DirectoryUpdate {
    destination: PathBuf,
    preserve_from: Option<PathBuf>,
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(unix)]
    mode: u32,
}

#[cfg(unix)]
fn open_directory(path: &Path) -> std::io::Result<fs::File> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(unix)]
fn prepare(
    destination: PathBuf,
    preserve_from: Option<PathBuf>,
    permissions: Permissions,
    sync: bool,
) -> Result<Option<DirectoryUpdate>, BcmrError> {
    let mode = permissions.mode() & 0o1777;
    let mut builder = fs::DirBuilder::new();
    builder.mode(mode | 0o700);
    let parent = super::destination_parent(&destination);
    let mut result = builder.create(&destination);
    if result
        .as_ref()
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        if sync {
            crate::core::io::create_dir_all_durable(parent)?;
        } else {
            fs::create_dir_all(parent)?;
        }
        result = builder.create(&destination);
    }
    let created = match result {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            crate::core::destination::validate_merge_directory(&destination)?;
            false
        }
        Err(error) => return Err(error.into()),
    };
    if created && sync {
        crate::core::io::durable_sync_directory_handle_strict(&open_directory(&destination)?)?;
        crate::core::io::durable_sync_directory_handle_strict(&fs::File::open(parent)?)?;
    }
    if preserve_from.is_none() && (!created || mode & 0o700 == 0o700) {
        return Ok(None);
    }
    let metadata = destination.symlink_metadata()?;
    if !metadata.is_dir() {
        return Err(BcmrError::DestinationChanged(destination));
    }
    Ok(Some(DirectoryUpdate {
        destination,
        preserve_from,
        identity: (metadata.dev(), metadata.ino()),
        mode: metadata.mode() & (mode | 0o2000),
    }))
}

pub(super) async fn prepare_directory(
    src: &Path,
    dst: &Path,
    permissions: &Permissions,
    cli: &Commands,
) -> Result<Option<DirectoryUpdate>, BcmrError> {
    let destination = dst.to_owned();
    let preserve_from = cli.is_preserve().then(|| src.to_owned());
    #[cfg(unix)]
    {
        let sync = cli.is_sync();
        let permissions = permissions.clone();
        tokio::task::spawn_blocking(move || prepare(destination, preserve_from, permissions, sync))
            .await?
    }
    #[cfg(not(unix))]
    {
        let _ = permissions;
        crate::core::destination::validate_merge_directory(dst)?;
        tokio::fs::create_dir_all(dst).await?;
        Ok(cli.is_preserve().then_some(DirectoryUpdate {
            destination,
            preserve_from,
        }))
    }
}

impl DirectoryUpdate {
    fn apply(self, sync: bool) -> Result<(), BcmrError> {
        let dst = &self.destination;
        let source = self.preserve_from.as_deref();
        let metadata = source.map(Path::metadata).transpose()?;
        if let (Some(source), Some(metadata)) = (source, metadata.as_ref()) {
            if !metadata.is_dir() {
                return Err(BcmrError::SourceChanged(source.to_owned()));
            }
        }
        #[cfg(unix)]
        {
            let directory = open_directory(dst)?;
            let current = directory.metadata()?;
            if self.identity != (current.dev(), current.ino()) {
                return Err(BcmrError::DestinationChanged(self.destination));
            }
            if let (Some(source), Some(metadata)) = (source, metadata) {
                super::preserve_staging_attributes(source, &directory, &metadata)?;
            } else {
                directory.set_permissions(Permissions::from_mode(self.mode & current.mode()))?;
            }
            if sync {
                crate::core::io::durable_sync_directory_handle_strict(&directory)?;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = sync;
            if let Some(metadata) = metadata {
                crate::core::destination::validate_merge_directory(dst)?;
                fs::set_permissions(dst, metadata.permissions())?;
                filetime::set_file_times(
                    dst,
                    filetime::FileTime::from_last_access_time(&metadata),
                    filetime::FileTime::from_last_modification_time(&metadata),
                )?;
            }
        }
        Ok(())
    }
}

pub(super) async fn finish_directories(
    updates: Vec<DirectoryUpdate>,
    sync: bool,
) -> Result<(), BcmrError> {
    if updates.is_empty() {
        return Ok(());
    }
    tokio::task::spawn_blocking(move || {
        for update in updates.into_iter().rev() {
            update.apply(sync)?;
        }
        Ok(())
    })
    .await?
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn final_permissions_never_apply_to_a_replaced_directory_or_link() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir(&source).unwrap();
        fs::set_permissions(&source, Permissions::from_mode(0o755)).unwrap();
        for symlink in [false, true] {
            let dst = temp.path().join(format!("target-{symlink}"));
            let update = prepare(
                dst.clone(),
                Some(source.clone()),
                Permissions::from_mode(0o755),
                false,
            )
            .unwrap()
            .unwrap();
            fs::rename(&dst, dst.with_extension("old")).unwrap();
            let other = temp.path().join(format!("other-{symlink}"));
            fs::create_dir(&other).unwrap();
            fs::set_permissions(&other, Permissions::from_mode(0o700)).unwrap();
            if symlink {
                std::os::unix::fs::symlink(&other, &dst).unwrap();
            } else {
                fs::rename(&other, &dst).unwrap();
            }
            assert!(update.apply(false).is_err());
            assert_eq!(dst.metadata().unwrap().mode() & 0o777, 0o700);
        }
    }
}
