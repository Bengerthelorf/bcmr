use crate::cli::Commands;
use crate::commands::copy;
use crate::core::error::BcmrError;
use crate::core::io as durable_io;
use crate::core::move_file::{rename_no_replace, LocalCleanupPlan};
use crate::core::traversal;
use crate::ui::display::{print_dry_run, ActionType};
use crate::ui::runner::ProgressHandle;
use crate::ui::utils::terminal_path;

use std::path::{Path, PathBuf};
use tokio::fs;

pub(crate) fn refuse_same_file_move(src: &Path, dst: &Path) -> std::result::Result<(), BcmrError> {
    if std::fs::symlink_metadata(dst)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(());
    }
    let same_spelling = std::path::absolute(src)? == std::path::absolute(dst)?;
    let same_entry = crate::core::move_file::same_entry(src, dst)?;
    let source_is_link = src.symlink_metadata()?.file_type().is_symlink();
    let destination_is_link = dst.symlink_metadata()?.file_type().is_symlink();
    // Preserve the existing protection against replacing a link's own target.
    // Two distinct link entries may share a referent, and an unavailable
    // referent must not prevent moving a dangling or cyclic link object.
    let same_referent =
        source_is_link != destination_is_link && crate::core::move_file::same_referent(src, dst);
    if same_spelling || same_entry || same_referent {
        return Err(BcmrError::InvalidInput(format!(
            "cannot move '{}' onto the same file '{}'",
            src.display(),
            dst.display()
        )));
    }

    Ok(())
}

fn is_cross_device_error(err: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        err.raw_os_error() == Some(libc::EXDEV)
    }

    #[cfg(windows)]
    {
        // 17 = ERROR_NOT_SAME_DEVICE
        err.raw_os_error() == Some(17)
    }

    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

pub async fn source_sizes(
    sources: &[PathBuf],
    recursive: bool,
    excludes: &[regex::Regex],
    progress: Option<ProgressHandle>,
) -> Result<(u64, Vec<u64>), BcmrError> {
    let sources = sources.to_vec();
    let excludes = excludes.to_vec();
    tokio::task::spawn_blocking(move || {
        let mut total = 0u64;
        let mut count = 0u64;
        let mut sizes = Vec::with_capacity(sources.len());
        for source in sources {
            let start = total;
            let selected = |entry: &walkdir::DirEntry| {
                !traversal::is_copy_excluded(&source, entry.path(), &excludes)
            };
            let walk = walkdir::WalkDir::new(&source).follow_root_links(false);
            for entry in walk.into_iter().filter_entry(selected) {
                crate::core::interrupt::check()?;
                let entry = entry?;
                let kind = entry.file_type();
                if kind.is_dir() {
                    if !recursive {
                        return Err(BcmrError::InvalidInput(format!(
                            "Source '{}' is a directory. Use -r flag for recursive move.",
                            source.display()
                        )));
                    }
                    continue;
                }
                if kind.is_file() {
                    let metadata = entry.metadata()?;
                    if !metadata.is_file() {
                        return Err(BcmrError::InvalidInput(format!(
                            "source type changed during scan: '{}'",
                            entry.path().display()
                        )));
                    }
                    total = total.checked_add(metadata.len()).ok_or_else(|| {
                        BcmrError::InvalidInput("selected source size exceeds u64".into())
                    })?;
                } else if !kind.is_symlink() {
                    return Err(BcmrError::InvalidInput(format!(
                        "unsupported source entry '{}'",
                        entry.path().display()
                    )));
                }
                count += 1;
                if count.is_multiple_of(64) {
                    if let Some(handle) = &progress {
                        handle.set_files_found(count);
                    }
                }
            }
            sizes.push(total - start);
        }
        if let Some(handle) = progress {
            handle.set_files_found(count);
        }
        Ok((total, sizes))
    })
    .await?
}

pub enum MoveOutcome {
    Renamed,
    CopiedFiles,
    NoFilePayload,
}

pub async fn move_path(
    src: &Path,
    dst: &Path,
    cli: &Commands,
    excludes: &[regex::Regex],
    progress: &ProgressHandle,
    approval: Option<&copy::OverwriteApproval>,
    source_size: u64,
) -> Result<MoveOutcome, BcmrError> {
    let recursive = cli.is_recursive();
    if traversal::is_copy_excluded(src, src, excludes) {
        return Ok(MoveOutcome::NoFilePayload);
    }
    let source_metadata = match src.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(BcmrError::SourceNotFound(src.to_path_buf()))
        }
        Err(error) => return Err(error.into()),
    };
    #[cfg(windows)]
    if cli.is_sync() {
        return Err(BcmrError::InvalidInput(
            "--sync cannot guarantee durable move publication on Windows; refusing before mutation"
                .into(),
        ));
    }

    if source_metadata.is_file() || source_metadata.file_type().is_symlink() {
        let dst_path = if crate::core::destination::local_is_directory(dst)? {
            dst.join(
                src.file_name()
                    .ok_or_else(BcmrError::invalid_source_file_name)?,
            )
        } else {
            dst.to_path_buf()
        };

        refuse_same_file_move(src, &dst_path)?;

        let original = copy::DestinationObservation::capture_for_replacement(&dst_path)?;
        if let Some(approval) = approval {
            approval.check(&dst_path)?;
        }
        let destination_exists = original.is_some();
        // An explicit prefix request on an existing file must survive the
        // same-filesystem shortcut, including when -f was supplied. Keep
        // ordinary resume's existing no-clobber guard unless forced.
        if destination_exists
            && source_metadata.is_file()
            && ((cli.is_append() && !cli.is_strict())
                || (cli.is_force() && (cli.is_resume() || cli.is_strict())))
        {
            if cli.is_dry_run() {
                let plan =
                    copy::plan_copy_exact(src, &dst_path, false, true, excludes, None).await?;
                copy::dry_run_plan(&plan, cli)?;
                return Ok(MoveOutcome::NoFilePayload);
            }
            return copy_exact_and_cleanup(src, &dst_path, cli, excludes, progress, approval).await;
        }
        if cli.is_dry_run() {
            let action = if destination_exists {
                ActionType::Overwrite
            } else {
                ActionType::Move
            };
            if crate::config::is_json_mode() {
                crate::ui::json::emit_path_plan(
                    &action.to_string().to_ascii_lowercase(),
                    src,
                    Some(&dst_path),
                    if source_metadata.is_file() {
                        "file"
                    } else {
                        "symlink"
                    },
                    source_metadata.is_file().then_some(source_metadata.len()),
                )?;
            } else {
                print_dry_run(
                    action,
                    &src.to_string_lossy(),
                    Some(&dst_path.to_string_lossy()),
                )?;
            }
            return Ok(MoveOutcome::NoFilePayload);
        }
        if destination_exists && !cli.is_force() {
            return Err(BcmrError::TargetExists(dst_path));
        }

        let file_size = if source_metadata.is_file() {
            source_metadata.len()
        } else {
            0
        };
        let file_name = src
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        if let Some(parent) = dst_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            if cli.is_sync() {
                durable_io::create_dir_all_durable_async(parent).await?;
            } else {
                fs::create_dir_all(parent).await?;
            }
        }
        if cli.is_sync() && source_metadata.is_file() {
            durable_io::durable_sync(&std::fs::File::open(src)?)?;
        }
        #[cfg(feature = "test-support")]
        copy::inject_destination_change(&dst_path, &cli.get_test_mode())?;
        crate::core::interrupt::check()?;
        let rename_result =
            if let Some(original) = original.filter(|_| cli.is_force() && !cli.is_append()) {
                if !original.matches_path(&dst_path)? {
                    return Err(BcmrError::DestinationChanged(dst_path));
                }
                std::fs::rename(src, &dst_path)
            } else {
                rename_no_replace(src, &dst_path)
            };
        if let Err(e) = rename_result {
            if is_cross_device_error(&e) {
                return copy_exact_and_cleanup(src, &dst_path, cli, excludes, progress, approval)
                    .await;
            } else if crate::core::move_file::is_target_exists(&e) {
                return Err(BcmrError::TargetExists(dst_path));
            } else {
                return Err(BcmrError::Io(e));
            }
        } else {
            if cli.is_sync() {
                sync_rename_parents(src, &dst_path)?;
            }
            progress.set_current_file(&file_name, file_size);
            progress.inc_renamed(file_size);
            if cli.is_verbose() {
                eprintln!(
                    "renamed '{}' -> '{}'",
                    terminal_path(src),
                    terminal_path(dst_path.as_ref())
                );
            }
        }
    } else if recursive && source_metadata.is_dir() {
        let src_name = src
            .file_name()
            .ok_or_else(BcmrError::invalid_source_dir_name)?;
        let new_dst = if crate::core::destination::local_is_directory(dst)? {
            dst.join(src_name)
        } else {
            dst.to_path_buf()
        };

        // The resolved destination is fixed for both rename and merge. Never
        // create a nested destination before rejecting self/descendant moves.
        if copy::is_dst_self_or_under_src(src, &new_dst)? {
            return Err(BcmrError::InvalidInput(format!(
                "cannot move directory '{}' into itself ('{}')",
                src.display(),
                new_dst.display()
            )));
        }
        if cli.is_dry_run() {
            let plan = copy::plan_copy_exact(src, &new_dst, true, true, excludes, None).await?;
            copy::dry_run_plan(&plan, cli)?;
            return Ok(MoveOutcome::NoFilePayload);
        }
        let destination_exists = match new_dst.symlink_metadata() {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => true,
            Ok(_) => return Err(BcmrError::TargetExists(new_dst)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        if !excludes.is_empty() || destination_exists {
            return copy_exact_and_cleanup(src, &new_dst, cli, excludes, progress, approval).await;
        } else {
            let dir_name = src
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();

            if let Some(parent) = new_dst
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                if cli.is_sync() {
                    durable_io::create_dir_all_durable_async(parent).await?;
                } else {
                    fs::create_dir_all(parent).await?;
                }
            }

            if let Err(e) = rename_no_replace(src, &new_dst) {
                if is_cross_device_error(&e) {
                    return copy_exact_and_cleanup(
                        src, &new_dst, cli, excludes, progress, approval,
                    )
                    .await;
                } else if crate::core::move_file::is_target_exists(&e) {
                    return Err(BcmrError::TargetExists(new_dst));
                } else {
                    return Err(e.into());
                }
            } else {
                if cli.is_sync() {
                    sync_rename_parents(src, &new_dst)?;
                }
                progress.set_current_file(&dir_name, source_size);
                progress.inc_renamed(source_size);
                if cli.is_verbose() {
                    eprintln!(
                        "renamed '{}' -> '{}'",
                        terminal_path(src),
                        terminal_path(new_dst.as_ref())
                    );
                }
            }
        }
    } else if source_metadata.is_dir() {
        return Err(BcmrError::InvalidInput(format!(
            "Source '{}' is a directory. Use -r flag for recursive move.",
            src.display()
        )));
    } else {
        return Err(BcmrError::SourceNotFound(src.to_path_buf()));
    };

    Ok(MoveOutcome::Renamed)
}

async fn copy_exact_and_cleanup(
    source: &Path,
    destination: &Path,
    cli: &Commands,
    excludes: &[regex::Regex],
    progress: &ProgressHandle,
    approval: Option<&copy::OverwriteApproval>,
) -> Result<MoveOutcome, BcmrError> {
    let mut cleanup = LocalCleanupPlan::capture_for_transfer(&[source.to_path_buf()], excludes)?;
    let plan = copy::plan_copy_exact(
        source,
        destination,
        cli.is_recursive(),
        true,
        excludes,
        Some(cleanup.transfer_inventory()?),
    )
    .await?;
    copy::execute_plan(&plan, cli, progress, Some(&mut cleanup), approval).await?;
    cleanup.remove().await?;
    if cli.is_sync() {
        sync_rename_parents(source, destination)?;
    }
    Ok(if plan.has_regular_files() {
        MoveOutcome::CopiedFiles
    } else {
        MoveOutcome::NoFilePayload
    })
}

fn sync_rename_parents(source: &Path, destination: &Path) -> Result<(), BcmrError> {
    let parent = |path: &Path| {
        path.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf()
    };
    let source_parent = parent(source);
    let destination_parent = parent(destination);
    #[cfg(unix)]
    for path in [&destination_parent, &source_parent] {
        durable_io::durable_sync_directory_handle_strict(&std::fs::File::open(path)?)?;
    }
    #[cfg(not(unix))]
    {
        let _ = (source_parent, destination_parent);
    }
    Ok(())
}
