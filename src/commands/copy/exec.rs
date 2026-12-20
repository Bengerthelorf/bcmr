use crate::cli::Commands;
use crate::core::checksum;
use crate::core::error::BcmrError;
use crate::core::move_file::{LocalCleanupPlan, LocalDeliveries};
use crate::ui::utils::terminal_path;

use crate::ui::runner::ProgressHandle;
use std::path::Path;
use tokio::fs;

use super::directories::{finish_directories, prepare_directory};
use super::file_copy::{copy_file, CopyFileOptions};
use super::overwrite::check_overwrite;
use super::plan::{CopyPlan, PlanEntry};
use super::symlinks::{check_symlink_overwrite, create_symlink_replacing};

pub async fn execute_plan(
    plan: &CopyPlan,
    cli: &Commands,
    progress: &ProgressHandle,
    cleanup: Option<&mut LocalCleanupPlan>,
    approval: Option<&super::OverwriteApproval>,
) -> Result<(), BcmrError> {
    let deliveries = cleanup.as_ref().map(|_| LocalDeliveries::default());
    #[cfg(not(unix))]
    if cli.is_sync() && !cli.is_dry_run() {
        return Err(BcmrError::InvalidInput(
            "--sync cannot guarantee durable local namespace publication on this platform; refusing before transfer".into(),
        ));
    }
    let test_mode = cli.get_test_mode();
    CopyFileOptions::from_cli(cli, test_mode.clone()).validate_reflink_compatibility()?;
    let count_files = matches!(cli, Commands::Copy { .. })
        || cli.copy_move_args().is_some_and(|args| !args.to.is_empty());
    if count_files {
        let count = plan
            .entries
            .iter()
            .filter(|e| !matches!(e, PlanEntry::CreateDir { .. }))
            .count();
        progress.set_files_found(count as u64);
        progress.set_total_items(count);
        progress.set_verify_mode(cli.is_verify() && plan.has_regular_files());
    }

    let mut updates = Vec::new();
    let mut directories = 0;
    for entry in &plan.entries {
        if let PlanEntry::CreateDir {
            src,
            dst,
            permissions,
        } = entry
        {
            updates.extend(prepare_directory(src, dst, permissions, cli).await?);
            directories += 1;
        }
    }

    use futures::stream::{self, StreamExt};

    let jobs = cli.local_jobs();
    let verbose = cli.is_verbose();

    for entry in &plan.entries {
        if let PlanEntry::Symlink {
            src,
            dst,
            target,
            kind,
        } = entry
        {
            progress.includes_links();
            check_symlink_overwrite(dst, *kind, cli)?;
            if let Some(approval) = approval {
                approval.check(dst)?;
            }
            if let Some(parent) = dst.parent().filter(|parent| !parent.as_os_str().is_empty()) {
                if cli.is_sync() {
                    crate::core::io::create_dir_all_durable_async(parent).await?;
                } else {
                    fs::create_dir_all(parent).await?;
                }
            }
            create_symlink_replacing(
                dst,
                target,
                *kind,
                cli.is_force(),
                cli.is_sync(),
                &test_mode,
            )
            .await?;
            if let Some(batch) = &deliveries {
                batch.record(src, dst, cli.is_preserve(), cli.is_sync())?;
            }
            if count_files {
                progress.inc_items_processed();
            }
            if verbose {
                eprintln!(
                    "'{}' -> '{}' (symlink)",
                    terminal_path(target.as_ref()),
                    terminal_path(dst.as_ref())
                );
            }
        }
    }

    let file_entries = plan.entries.iter().filter_map(|e| match e {
        PlanEntry::CopyFile { src, dst, .. } => Some((src, dst)),
        _ => None,
    });

    let stream = stream::iter(file_entries).map(|(src, dst)| {
        let batch = deliveries.as_ref();
        let opts = CopyFileOptions::from_cli(cli, test_mode.clone());
        async move {
            check_overwrite(dst, cli).await?;
            copy_file(src, dst, opts, progress, approval).await?;
            if let Some(batch) = batch {
                batch.record(src, dst, cli.is_preserve(), cli.is_sync())?;
            }
            if count_files {
                progress.inc_items_processed();
            }
            if verbose {
                eprintln!(
                    "'{}' -> '{}'",
                    terminal_path(src.as_ref()),
                    terminal_path(dst.as_ref())
                );
            }
            Ok::<(), BcmrError>(())
        }
    });

    let mut buf = stream.buffer_unordered(jobs);
    while let Some(res) = buf.next().await {
        res?;
    }

    drop(buf);
    finish_directories(updates, cli.is_sync()).await?;
    crate::ui::operation::record_directories(directories);

    if let (Some(cleanup), Some(batch)) = (cleanup, deliveries) {
        for entry in &plan.entries {
            if let PlanEntry::CreateDir { src, dst, .. } = entry {
                batch.record(src, dst, cli.is_preserve(), cli.is_sync())?;
            }
        }
        cleanup.attach(batch)?;
    }
    Ok(())
}

/// Apply metadata to the retained file object. No chmod, xattr or timestamp
/// operation may follow a new occupant of the temporary pathname.
pub(crate) fn preserve_staging_attributes(
    _src: &Path,
    stage: &std::fs::File,
    metadata: &std::fs::Metadata,
) -> std::result::Result<Option<bool>, BcmrError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        use xattr::FileExt;
        super::file_copy::copy_xattrs(_src, |name, value| stage.set_xattr(name, value))?;
        // New file ownership must not turn copied bytes into privileged code.
        stage.set_permissions(std::fs::Permissions::from_mode(
            metadata.permissions().mode() & if metadata.is_dir() { 0o1777 } else { 0o777 },
        ))?;
    }
    let atime = filetime::FileTime::from_last_access_time(metadata);
    let mtime = filetime::FileTime::from_last_modification_time(metadata);
    filetime::set_file_handle_times(stage, Some(atime), Some(mtime))?;
    // Windows READONLY is applied only after the precommit checks.
    #[cfg(windows)]
    return Ok(Some(metadata.permissions().readonly()));
    #[cfg(not(windows))]
    Ok(None)
}

pub(crate) async fn verify_copy(
    src: &Path,
    dst: &Path,
    destination: std::fs::File,
    inline_src_hash: Option<blake3::Hash>,
) -> Result<(), BcmrError> {
    let src_path = src.to_path_buf();
    let source = async move {
        if let Some(hash) = inline_src_hash {
            Ok(hash.to_hex().to_string())
        } else {
            Ok::<_, BcmrError>(
                tokio::task::spawn_blocking(move || checksum::calculate_hash(&src_path)).await??,
            )
        }
    };
    let (src_hash, dst_hash) = tokio::join!(
        source,
        tokio::task::spawn_blocking(move || checksum::calculate_hash_file(destination)),
    );
    if src_hash? != dst_hash?? {
        return Err(BcmrError::VerificationError(dst.to_path_buf()));
    }
    Ok(())
}
