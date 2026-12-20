use super::{
    preserve_directories, progress_mode, transfer_data, transfer_options_from_cli, TransferItem,
    TransferTreePlan, STRIPING_MIN_FILE_SIZE,
};
use crate::cli::Commands;
use crate::core::checksum::bytes_to_hex;
use crate::core::file_metadata::PortableFileMetadata;
use crate::core::remote::staged_upload::StagedUpload;
use crate::core::remote::{check_resume_state, ResumeDecision};
use crate::core::serve_client::{FileTransfer, ServeClient, ServeClientPool};
use crate::ui::runner::ProgressRunner;
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

type UploadMetadata = std::collections::HashMap<PathBuf, PortableFileMetadata>;

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
struct ServeFallback {
    message: String,
    unsupported: bool,
}

fn fallback_error(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(ServeFallback {
        message: message.into(),
        unsupported: true,
    })
}

pub(super) fn allows_legacy_fallback(error: &anyhow::Error) -> bool {
    error.downcast_ref::<ServeFallback>().is_some()
}

pub(super) fn unsupported_operation(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ServeFallback>()
        .is_some_and(|f| f.unsupported)
}

async fn connect_pool(
    args: &Commands,
    target: &str,
    size: usize,
    files: usize,
) -> Result<(ServeClientPool, bool)> {
    let mut direct = args.use_direct_tcp();
    let mut requested = size;
    loop {
        let connecting = ProgressRunner::waiting("Connecting");
        let result = crate::core::interrupt::read_only(ServeClientPool::connect_available(
            target,
            args.protocol_caps(),
            requested,
            direct,
        ))
        .await;
        drop(connecting);
        crate::core::interrupt::check()?;
        match result {
            Ok(pool) => {
                if pool.len() < requested {
                    super::report_fallback(
                        args,
                        "reduced_parallelism",
                        &format!(
                            "Opened {} of {requested} serve connections. Continuing with {}.",
                            pool.len(),
                            pool.len()
                        ),
                    );
                }
                return Ok((pool, direct));
            }
            Err(error) if error.prohibits_fallback() => return Err(error.into()),
            Err(_) if direct => {
                crate::core::interrupt::check()?;
                direct = false;
                requested = requested.min(files).max(1);
                super::report_fallback(
                    args,
                    "direct_unavailable",
                    "Direct connection unavailable. Trying serve over SSH.",
                );
            }
            Err(error) => {
                return Err(ServeFallback {
                    message: format!("serve unavailable: {error}"),
                    unsupported: false,
                }
                .into())
            }
        }
    }
}

enum UploadDecision {
    Skip,
    Overwrite,
    Append(u64),
}

async fn upload_resume_offset(
    pool: &mut ServeClientPool,
    args: &Commands,
    local_src: &Path,
    remote_path: &str,
    local_size: u64,
) -> Result<Option<UploadDecision>> {
    let opts = transfer_options_from_cli(args);
    if !(opts.resume || opts.append || opts.strict) {
        return Ok(None);
    }
    let existing_size = match pool.first_mut().stat(remote_path).await {
        Ok((size, _mtime, is_dir)) => {
            if is_dir {
                bail!("remote path {remote_path} is a directory");
            }
            Some(size)
        }
        Err(error) if crate::core::remote::backend::missing(&error) => None,
        Err(error) => return Err(error.into()),
    };
    if existing_size.is_none() {
        return Ok(None);
    }
    let local_clone = local_src.to_path_buf();
    let remote_str = remote_path.to_string();
    let decision = check_resume_state(
        &opts,
        existing_size,
        local_size,
        async move || {
            let bytes = pool_hash(pool, &remote_str, None).await?;
            Ok(bytes_to_hex(&bytes))
        },
        async move || {
            let p = local_clone.clone();
            let h = tokio::task::spawn_blocking(move || crate::core::checksum::calculate_hash(&p))
                .await??;
            Ok(h)
        },
        async move |limit| {
            let p = local_src.to_path_buf();
            let h = tokio::task::spawn_blocking(move || {
                crate::core::checksum::calculate_partial_hash(&p, limit)
            })
            .await??;
            Ok(h)
        },
    )
    .await?;
    Ok(Some(to_upload_decision(decision)))
}

async fn pool_hash(
    pool: &mut ServeClientPool,
    remote: &str,
    limit: Option<u64>,
) -> Result<[u8; 32], crate::core::error::BcmrError> {
    pool.first_mut().hash(remote, 0, limit).await
}

fn to_upload_decision(d: ResumeDecision) -> UploadDecision {
    if d.skip_entirely {
        UploadDecision::Skip
    } else if d.use_append_mode && d.skip_bytes > 0 {
        UploadDecision::Append(d.skip_bytes)
    } else {
        UploadDecision::Overwrite
    }
}

fn serve_upload_pool_size(file_count: usize, parallel: usize, serial: bool) -> usize {
    if serial {
        1
    } else {
        file_count.min(parallel).max(1)
    }
}

/// Large files run one at a time over ranges. Small files run in parallel
/// afterwards. Do not open a connection for every theoretical range.
fn serve_download_pool_size(
    sizes: impl Iterator<Item = u64>,
    parallel: usize,
    direct: bool,
) -> usize {
    let mut small = 0usize;
    let mut stripes = 1usize;
    for size in sizes {
        if direct && size >= STRIPING_MIN_FILE_SIZE {
            stripes = stripes.max(ServeClientPool::stripe_limit(size));
        } else {
            small += 1;
        }
    }
    small.max(stripes).min(parallel).max(1)
}

/// Check the prepared file on the remote filesystem, including any copied
/// prefix. A hash of the bytes received over the wire cannot cover later
/// metadata-copy operations that may replace the staged inode.
async fn verify_stage(
    client: &mut ServeClient,
    file: &TransferItem,
    stage: &StagedUpload,
    received_hash: Option<&[u8; 32]>,
) -> Result<()> {
    let source = file.local_path.clone();
    let (local, remote) = tokio::join!(
        tokio::task::spawn_blocking(move || crate::core::checksum::calculate_hash(&source)),
        client.hash(&stage.remote().path, 0, None)
    );
    let remote = remote?;
    if bytes_to_hex(&remote) != local?? || received_hash.is_some_and(|hash| *hash != remote) {
        bail!("hash mismatch for {}", file.local_path.display());
    }
    Ok(())
}

/// Older peers may append directly to the requested path. Never pass them
/// the published name for an offset PUT, even when -V was not requested.
async fn upload_suffix(
    pool: &mut ServeClientPool,
    file: &TransferItem,
    offset: u64,
    runner: &ProgressRunner,
    metadata: Option<PortableFileMetadata>,
) -> Result<()> {
    let mut stage = StagedUpload::create(&file.remote, true).await?;
    let result = async {
        runner.set_current_file(
            &file
                .local_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy(),
            file.size,
        );
        stage.seed_prefix(offset).await?;
        runner.inc_skipped(offset);
        transfer_data(pool.first_mut().put_at_with_progress(
            &stage.remote().path,
            &file.local_path,
            offset..file.size,
            &runner.inc_callback(),
        ))
        .await?;
        stage.prepare().await?;
        {
            let _verification = runner.verifying();
            verify_stage(pool.first_mut(), file, &stage, None).await?;
        }
        if let Some(metadata) = metadata {
            crate::core::remote::set_remote_attrs(stage.remote(), metadata).await?;
        }
        crate::core::interrupt::check()?;
        stage.commit().await?;
        runner.inc_items_processed();
        Ok(())
    }
    .await;
    if result.is_err() {
        stop_failed_upload(pool).await;
    }
    stage.cleanup().await;
    result
}

pub(super) async fn handle_serve_upload(
    args: &Commands,
    plan: &mut TransferTreePlan,
    ssh_target: &str,
    parallel: usize,
) -> Result<()> {
    crate::core::interrupt::check()?;
    if args.is_dry_run() {
        return Err(fallback_error("serve: dry-run fallback to legacy"));
    }
    let original_metadata: UploadMetadata = if args.is_preserve() {
        plan.files
            .iter()
            .map(|file| {
                Ok((
                    file.local_path.clone(),
                    super::endpoint::local_metadata(&file.local_path.metadata()?),
                ))
            })
            .collect::<std::io::Result<_>>()?
    } else {
        Default::default()
    };
    let serial = args.is_resume() || args.is_strict() || args.is_append();
    if !plan.directories.is_empty() && serial {
        return Err(fallback_error(
            "serve: recursive --resume/--strict/--append not supported, fallback to legacy",
        ));
    }
    if plan.files.is_empty() && plan.directories.is_empty() {
        return Ok(());
    }
    if args.is_sync() && (args.is_preserve() || args.is_verify()) {
        bail!("--sync cannot guarantee durable remote namespace publication with --preserve or --verify uploads; refusing before transfer");
    }
    let pool_size = serve_upload_pool_size(plan.files.len(), parallel, serial);
    let (mut pool, direct) = connect_pool(args, ssh_target, pool_size, plan.files.len()).await?;
    if args.is_sync() && !pool.supports_sync() {
        pool.close().await?;
        bail!("--sync requires every remote serve connection to advertise CAP_SYNC; refusing before transfer");
    }
    crate::core::interrupt::check()?;
    crate::ui::operation::set_backend(if direct { "direct" } else { "serve" });
    let runner = ProgressRunner::new_without_signal_handler(
        plan.total_size,
        progress_mode(args),
        args.is_quiet(),
        crate::config::is_json_mode(),
    )?;
    runner.set_operation_type("Uploading (serve)");
    runner.set_total_items(plan.files.len());
    runner.set_files_found(plan.files.len() as u64);
    runner.set_verify_mode(args.is_verify() && !plan.files.is_empty());
    for directory in &plan.directories {
        crate::core::interrupt::check()?;
        pool.mkdir(&directory.remote.path).await?;
    }

    if serial {
        for file in plan.files.drain(..) {
            crate::core::interrupt::check()?;
            let decision = upload_resume_offset(
                &mut pool,
                args,
                &file.local_path,
                &file.remote.path,
                file.size,
            )
            .await?;
            if matches!(&decision, Some(UploadDecision::Skip))
                && !args.is_sync()
                && !args.is_preserve()
            {
                runner.set_current_file(
                    &file
                        .local_path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy(),
                    file.size,
                );
                runner.inc_skipped(file.size);
                runner.inc_items_processed();
                continue;
            }
            // There is no fsync-only request. A zero-offset PUT is the only
            // durable publication path also understood by older CAP_SYNC peers.
            let mut offset = match decision {
                Some(UploadDecision::Append(offset)) if !args.is_sync() => offset,
                _ => 0,
            };
            if offset > 0 && !pool.first_mut().supports_put_offset() {
                super::report_fallback(
                    args,
                    "offset_unsupported",
                    "Remote serve lacks offset PUT. Uploading the complete file.",
                );
                offset = 0;
            }
            if offset == 0 {
                serve_upload_fresh_files(
                    &mut pool,
                    vec![file],
                    &runner,
                    args,
                    args.is_force() || decision.is_some(),
                    &original_metadata,
                )
                .await?;
                continue;
            }
            upload_suffix(
                &mut pool,
                &file,
                offset,
                &runner,
                original_metadata.get(&file.local_path).copied(),
            )
            .await?;
        }
    } else {
        serve_upload_fresh_files(
            &mut pool,
            std::mem::take(&mut plan.files),
            &runner,
            args,
            args.is_force(),
            &original_metadata,
        )
        .await?;
    }
    if args.is_preserve() {
        preserve_directories(&plan.directories, true, args.is_sync()).await?;
    }
    pool.close().await?;
    crate::ui::operation::record_directories(plan.directories.len());
    runner.finish_ok()
}

async fn stop_failed_upload(pool: &mut ServeClientPool) {
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), pool.close_in_place()).await;
}

async fn transfer_serve_batch(
    pool: &mut ServeClientPool,
    mut files: Vec<FileTransfer>,
    overwrite: bool,
    runner: &ProgressRunner,
    staged: bool,
) -> Result<Vec<[u8; 32]>> {
    if files.len() == 1 {
        let file = files.pop().expect("one transfer");
        (runner.file_callback())(
            &file.local.file_name().unwrap_or_default().to_string_lossy(),
            file.size,
        );
        let hash = transfer_data(pool.first_mut().put_with_progress(
            &file.remote,
            &file.local,
            file.size,
            overwrite,
            &runner.inc_callback(),
            &runner.skip_callback(),
        ))
        .await?;
        if !staged {
            runner.inc_items_processed();
        }
        return Ok(vec![hash]);
    }
    use crate::core::serve_client::UploadEvent;
    runner.set_parallel_mode(pool.len().min(files.len()));
    let handle = runner.handle();
    let writer = runner.handle();
    Ok(transfer_data(pool.put_files_observed(
        files,
        overwrite,
        move |slot, path, size, event| match event {
            UploadEvent::Started => writer.start_worker(slot, path, size),
            UploadEvent::Chunk(delta) => writer.advance_worker(slot, delta, false),
            UploadEvent::Sent => writer.finish_worker(slot),
        },
        move |_index, path, size| {
            handle.record_completed_file(path, size, !staged);
        },
    ))
    .await?)
}

async fn serve_upload_fresh_files(
    pool: &mut ServeClientPool,
    files: Vec<TransferItem>,
    runner: &ProgressRunner,
    args: &Commands,
    allow_overwrite: bool,
    original_metadata: &UploadMetadata,
) -> Result<()> {
    if args.is_sync() && (args.is_preserve() || args.is_verify()) {
        bail!("--sync cannot guarantee durable remote namespace publication with --preserve or --verify uploads; refusing before transfer");
    }
    if !args.is_preserve() && !args.is_verify() {
        let transfers = files
            .into_iter()
            .map(|file| FileTransfer {
                remote: file.remote.path,
                local: file.local_path,
                size: file.size,
                metadata: None,
            })
            .collect();
        let result = transfer_serve_batch(pool, transfers, allow_overwrite, runner, false).await;
        if result.is_err() {
            stop_failed_upload(pool).await;
        }
        return result.map(|_| ());
    }

    // The PUT protocol publishes before returning its hash and has no metadata
    // payload. Keep -V and -p private until their checks finish, then publish
    // through the same exact-target transaction used by legacy uploads.
    let parents = files
        .iter()
        .filter_map(|file| file.remote.path.rsplit_once('/').map(|(parent, _)| parent))
        .filter(|parent| !parent.is_empty())
        .collect::<std::collections::BTreeSet<_>>();
    for parent in parents {
        pool.mkdir(parent).await?;
    }
    // Bound metadata subprocesses independently of data streams. Always
    // collect every creation result, even when one member of a batch failed,
    // so all successful private stages remain reachable for cleanup.
    let width = pool.len().clamp(1, 4);
    let mut stages = Vec::with_capacity(files.len());
    let result: Result<()> = async {
        for group in files.chunks(width) {
            crate::core::interrupt::check()?;
            let mut failure = None;
            for outcome in futures::future::join_all(
                group
                    .iter()
                    .map(|file| StagedUpload::create(&file.remote, allow_overwrite)),
            )
            .await
            {
                match outcome {
                    Ok(stage) => stages.push(stage),
                    Err(error) => {
                        failure.get_or_insert(error);
                    }
                }
            }
            if let Some(error) = failure {
                return Err(error.into());
            }
        }
        let transfers = files
            .iter()
            .zip(&stages)
            .map(|(file, stage)| FileTransfer {
                remote: stage.remote().path.clone(),
                local: file.local_path.clone(),
                size: file.size,
                metadata: None,
            })
            .collect();
        let hashes = transfer_serve_batch(pool, transfers, false, runner, true).await?;
        if hashes.len() != files.len() {
            bail!("serve upload returned an incomplete hash list");
        }
        for ((files, stages), hashes) in files
            .chunks(width)
            .zip(stages.chunks_mut(width))
            .zip(hashes.chunks(width))
        {
            crate::core::interrupt::check()?;
            let operations = files
                .iter()
                .zip(stages)
                .zip(hashes)
                .zip(pool.members_mut())
                .map(|(((file, stage), hash), client)| async move {
                    stage.prepare().await?;
                    if args.is_verify() {
                        let _verification = runner.verifying();
                        verify_stage(client, file, stage, Some(hash)).await?;
                    }
                    if args.is_preserve() {
                        crate::core::remote::set_remote_attrs(
                            stage.remote(),
                            original_metadata[&file.local_path],
                        )
                        .await?;
                    }
                    Ok::<(), anyhow::Error>(())
                });
            // Finish every outstanding preparation before any cleanup. The
            // publish loop below is ordered and starts only after all checks.
            for result in futures::future::join_all(operations).await {
                result?;
            }
        }
        for stage in &mut stages {
            crate::core::interrupt::check()?;
            stage.commit().await?;
            runner.inc_items_processed();
        }
        Ok(())
    }
    .await;
    if result.is_err() {
        stop_failed_upload(pool).await;
    }
    for group in stages.chunks(width) {
        futures::future::join_all(group.iter().map(StagedUpload::cleanup)).await;
    }
    result
}

pub(super) async fn handle_serve_download(
    args: &Commands,
    plan: &mut TransferTreePlan,
    ssh_target: &str,
    parallel: usize,
) -> Result<()> {
    #[cfg(windows)]
    if args.is_sync() {
        bail!("--sync cannot guarantee durable local namespace publication on Windows; refusing before transfer");
    }
    if args.is_resume() || args.is_strict() || args.is_append() {
        return Err(fallback_error(
            "serve: download --resume/--strict/--append not yet supported, fallback to legacy",
        ));
    }
    crate::core::interrupt::check()?;
    if args.is_dry_run() {
        return Err(fallback_error("serve: dry-run fallback to legacy"));
    }
    if plan.files.is_empty() && plan.directories.is_empty() {
        return Ok(());
    }
    let parallel = serve_download_pool_size(
        plan.files.iter().map(|f| f.size),
        parallel,
        args.use_direct_tcp(),
    );
    let (mut pool, direct) = connect_pool(args, ssh_target, parallel, plan.files.len()).await?;
    crate::core::interrupt::check()?;
    crate::ui::operation::set_backend(if direct { "direct" } else { "serve" });
    let runner = ProgressRunner::new_without_signal_handler(
        plan.total_size,
        progress_mode(args),
        args.is_quiet(),
        crate::config::is_json_mode(),
    )?;
    runner.set_operation_type("Downloading (serve)");
    runner.set_total_items(plan.files.len());
    runner.set_files_found(plan.files.len() as u64);
    runner.set_verify_mode(args.is_verify() && !plan.files.is_empty());
    for directory in &plan.directories {
        crate::core::interrupt::check()?;
        if args.is_sync() {
            crate::core::io::create_dir_all_durable_async(&directory.local_path).await?;
        } else {
            tokio::fs::create_dir_all(&directory.local_path).await?;
        }
    }
    let use_stripe = direct && pool.len() > 1;
    let mut big_files = Vec::new();
    let mut files_to_get = Vec::new();
    for item in plan.files.drain(..) {
        crate::core::interrupt::check()?;
        let metadata = if args.is_preserve() {
            Some(crate::core::remote::get_remote_attrs(&item.remote).await?)
        } else {
            None
        };
        let transfer = FileTransfer {
            remote: item.remote.path,
            local: item.local_path,
            size: item.size,
            metadata,
        };
        if use_stripe && transfer.size >= STRIPING_MIN_FILE_SIZE {
            big_files.push(transfer);
        } else {
            files_to_get.push(transfer);
        }
    }
    for file in big_files {
        (runner.file_callback())(
            &file.local.file_name().unwrap_or_default().to_string_lossy(),
            file.size,
        );
        transfer_data(pool.download_striped(
            &file,
            args.is_sync(),
            args.is_force(),
            args.is_verify(),
            &runner.inc_callback(),
        ))
        .await?;
        runner.inc_items_processed();
    }
    if !files_to_get.is_empty() {
        use crate::core::serve_client::DownloadEvent;
        let workers = pool.len().min(files_to_get.len());
        runner.set_parallel_mode(workers);
        let handle = runner.handle();
        transfer_data(pool.get_files_observed(
            files_to_get,
            args.is_sync(),
            args.is_verify(),
            args.is_force(),
            move |slot, _index, path, size, event| match event {
                DownloadEvent::Started => handle.start_worker(slot, path, size),
                DownloadEvent::Chunk { delta, .. } => handle.advance_worker(slot, delta, false),
                DownloadEvent::Verifying => handle.verifying_download(slot, path, size),
                DownloadEvent::Published => {
                    handle.finish_worker(slot);
                    handle.inc_items_processed();
                }
            },
        ))
        .await?;
    }
    crate::core::interrupt::check()?;
    if args.is_preserve() {
        preserve_directories(&plan.directories, false, args.is_sync()).await?;
    }
    pool.close().await?;
    crate::ui::operation::record_directories(plan.directories.len());
    runner.finish_ok()
}

#[cfg(test)]
mod fallback_tests {
    use super::super::add_transfer_size;
    use super::{allows_legacy_fallback, fallback_error, serve_upload_pool_size};

    #[test]
    fn only_typed_preflight_failures_allow_legacy_fallback() {
        assert!(allows_legacy_fallback(&fallback_error(
            "serve unavailable: protocol negotiation failed"
        )));
        assert!(
            !allows_legacy_fallback(&anyhow::anyhow!(
                "transfer failed after mutation; dry-run fallback"
            )),
            "message text alone must never authorize a second transport to mutate the destination"
        );
        assert!(!allows_legacy_fallback(&anyhow::anyhow!(
            "destination changed during atomic publish"
        )));
    }

    #[test]
    fn aggregate_transfer_size_fails_closed_on_overflow() {
        let mut total = u64::MAX - 1;
        assert!(add_transfer_size(&mut total, 2).is_err());
        assert_eq!(total, u64::MAX - 1);
    }

    #[test]
    fn striping_matches_the_work_and_explicit_parallelism_limit() {
        use super::{serve_download_pool_size as size, STRIPING_MIN_FILE_SIZE as LARGE};
        assert_eq!(size([LARGE].into_iter(), 128, true), 4);
        assert_eq!(size([LARGE, LARGE, LARGE].into_iter(), 8, true), 4);
        assert_eq!(size([LARGE, 1, 2, 3, 4, 5].into_iter(), 8, true), 5);
        assert_eq!(size([LARGE].into_iter(), 128, false), 1);
        assert_eq!(size([u64::MAX].into_iter(), 2, true), 2);
    }

    #[test]
    fn single_file_upload_does_not_open_unused_parallel_sessions() {
        assert_eq!(serve_upload_pool_size(0, 8, false), 1);
        assert_eq!(serve_upload_pool_size(1, 8, false), 1);
        assert_eq!(serve_upload_pool_size(3, 8, false), 3);
        assert_eq!(serve_upload_pool_size(12, 8, false), 8);
        assert_eq!(serve_upload_pool_size(12, 8, true), 1);
    }
}
