use crate::cli::Commands;
use crate::core::error::BcmrError;
use crate::ui::utils::terminal_path;

use crate::ui::runner::ProgressHandle;
use std::path::{Path, PathBuf};
use tokio::fs;

use super::directories::{finish_directories, prepare_directory};
use super::file_copy::{copy_file, CopyFileOptions};
use super::overwrite::check_overwrite;
use super::plan::{scan_sources, PlanEntry};
use super::symlinks::{check_symlink_overwrite, create_symlink_replacing};

enum ScanMessage {
    Entry(PlanEntry),
    Done(usize),
}

pub async fn pipeline_copy(
    sources: &[PathBuf],
    dst: &Path,
    cli: &Commands,
    excludes: &[regex::Regex],
    progress: &ProgressHandle,
) -> Result<(), BcmrError> {
    #[cfg(not(unix))]
    if cli.is_sync() && !cli.is_dry_run() {
        return Err(BcmrError::InvalidInput(
            "--sync cannot guarantee durable local namespace publication on this platform; refusing before transfer".into(),
        ));
    }
    let test_mode = cli.get_test_mode();
    CopyFileOptions::from_cli(cli, test_mode.clone()).validate_reflink_compatibility()?;
    let recursive = cli.is_recursive();
    let no_deref = cli.is_no_deref() || matches!(cli, Commands::Move { .. });
    let jobs = cli.local_jobs();
    let verbose = cli.is_verbose();
    let scan_progress = progress.clone();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<ScanMessage>(256);

    let sources = sources.to_vec();
    let dst = dst.to_path_buf();
    let excludes = excludes.to_vec();
    let scanner = tokio::task::spawn_blocking(move || {
        let mut total_size = 0u64;
        let mut files_found = 0usize;

        let result = scan_sources(
            &sources,
            &dst,
            recursive,
            no_deref,
            &excludes,
            |entry, size| {
                if !matches!(entry, PlanEntry::CreateDir { .. }) {
                    total_size = total_size.checked_add(size).ok_or_else(|| {
                        BcmrError::InvalidInput("selected source size exceeds u64".into())
                    })?;
                    files_found += 1;
                    scan_progress.with(|renderer| {
                        renderer.set_total_bytes(total_size);
                        renderer.set_files_found(files_found as u64);
                    });
                }
                tx.blocking_send(ScanMessage::Entry(entry))
                    .map_err(|_| BcmrError::Cancelled)
            },
        );

        if result.is_ok() {
            scan_progress.with(|renderer| {
                renderer.set_total_items(files_found);
                renderer.set_scanning(false);
            });
        }
        let _ = tx.blocking_send(ScanMessage::Done(files_found));
        result
    });

    let mut updates = Vec::new();
    let mut directories = 0;
    let mut in_flight = tokio::task::JoinSet::new();
    let mut has_files = false;

    while let Some(msg) = rx.recv().await {
        match msg {
            ScanMessage::Entry(entry) => match entry {
                PlanEntry::CreateDir {
                    src,
                    dst,
                    permissions,
                } => {
                    updates.extend(prepare_directory(&src, &dst, &permissions, cli).await?);
                    directories += 1;
                }
                PlanEntry::CopyFile {
                    ref src, ref dst, ..
                } => {
                    has_files = true;
                    check_overwrite(dst, cli).await?;

                    while in_flight.len() >= jobs {
                        match in_flight.join_next().await {
                            Some(res) => res??,
                            None => break,
                        }
                    }

                    let src = src.clone();
                    let dst = dst.clone();
                    let opts = CopyFileOptions::from_cli(cli, test_mode.clone());
                    let cb = progress.clone();
                    in_flight.spawn(async move {
                        copy_file(&src, &dst, opts, &cb, None).await?;
                        cb.inc_items_processed();
                        if verbose {
                            eprintln!(
                                "'{}' -> '{}'",
                                terminal_path(src.as_ref()),
                                terminal_path(dst.as_ref())
                            );
                        }
                        Ok::<(), BcmrError>(())
                    });
                }
                PlanEntry::Symlink {
                    ref dst,
                    ref target,
                    kind,
                    ..
                } => {
                    progress.includes_links();
                    check_symlink_overwrite(dst, kind, cli)?;
                    if let Some(parent) =
                        dst.parent().filter(|parent| !parent.as_os_str().is_empty())
                    {
                        if cli.is_sync() {
                            crate::core::io::create_dir_all_durable_async(parent).await?;
                        } else {
                            fs::create_dir_all(parent).await?;
                        }
                    }
                    create_symlink_replacing(
                        dst,
                        target,
                        kind,
                        cli.is_force(),
                        cli.is_sync(),
                        &test_mode,
                    )
                    .await?;
                    progress.inc_items_processed();
                    if verbose {
                        eprintln!(
                            "'{}' -> '{}' (symlink)",
                            terminal_path(target.as_ref()),
                            terminal_path(dst.as_ref())
                        );
                    }
                }
            },
            ScanMessage::Done(count) => {
                progress.with(|renderer| {
                    renderer.set_total_items(count);
                    renderer.set_verify_mode(cli.is_verify() && has_files);
                    renderer.set_scanning(false);
                });
                break;
            }
        }
    }

    while let Some(res) = in_flight.join_next().await {
        res??;
    }

    scanner.await??;

    finish_directories(updates, cli.is_sync()).await?;
    crate::ui::operation::record_directories(directories);
    Ok(())
}
