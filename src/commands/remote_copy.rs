use crate::cli::{Commands, ProgressMode};
use crate::config::CONFIG;
use crate::core::error::BcmrError;
use crate::core::remote::{self, parse_remote_path, RemotePath};
use crate::ui::runner::{ProgressHandle, ProgressRunner};
use anyhow::Result;
use std::path::{Path, PathBuf};

mod composite;
mod endpoint;
mod legacy;
mod links;
mod preflight;
mod serve;

use legacy::{handle_remote_download, handle_remote_upload};
use serve::{handle_serve_download, handle_serve_upload};

pub(super) fn transfer_options_from_cli(cli: &Commands) -> remote::TransferOptions {
    remote::TransferOptions {
        force: cli.is_force(),
        preserve: cli.is_preserve(),
        verify: cli.is_verify(),
        resume: cli.is_resume(),
        strict: cli.is_strict(),
        append: cli.is_append(),
        sync: cli.is_sync(),
    }
}

pub fn progress_mode(args: &Commands) -> ProgressMode {
    let requested = match args.progress_mode() {
        ProgressMode::Auto => match CONFIG.progress.style.to_ascii_lowercase().as_str() {
            "tui" | "fancy" => ProgressMode::Tui,
            "inline" => ProgressMode::Inline,
            "plain" => ProgressMode::Plain,
            "off" => ProgressMode::Off,
            _ => ProgressMode::Auto,
        },
        explicit => explicit,
    };
    // Per-file diagnostics share the terminal cursor with the live renderer.
    // Keep verbose output in scrollback instead of redrawing over those lines.
    if args.is_verbose() && requested != ProgressMode::Off {
        return ProgressMode::Plain;
    }
    requested
}

fn report_fallback(args: &Commands, reason: &'static str, message: &str) {
    crate::ui::operation::record_fallback(reason);
    if CONFIG.transfer.fallback_warning && !args.is_quiet() && !crate::config::is_json_mode() {
        eprintln!("bcmr: {message}");
    }
}

fn emit_tree_plan(
    directories: &[DirectoryTransfer],
    files: &[TransferItem],
    upload: bool,
) -> Result<()> {
    for directory in directories {
        emit_transfer_plan(
            &directory.local_path,
            &directory.remote,
            upload,
            "directory",
            None,
        )?;
    }
    for file in files {
        emit_transfer_plan(
            &file.local_path,
            &file.remote,
            upload,
            "file",
            Some(file.size),
        )?;
    }
    Ok(())
}

fn emit_transfer_plan(
    local: &std::path::Path,
    remote: &RemotePath,
    upload: bool,
    kind: &str,
    size: Option<u64>,
) -> Result<()> {
    let remote = remote.display();
    let remote = std::path::Path::new(&remote);
    if upload {
        crate::ui::json::emit_path_plan("upload", local, Some(remote), kind, size)?;
    } else {
        crate::ui::json::emit_path_plan("download", remote, Some(local), kind, size)?;
    }
    Ok(())
}

pub(super) struct TransferItem {
    pub local_path: PathBuf,
    pub remote: RemotePath,
    pub size: u64,
    pub is_upload: bool,
}

pub(super) const COMPRESSED_EXTENSIONS: &[&str] = &[
    "gz", "bz2", "xz", "zst", "lz4", "zip", "rar", "7z", "jpg", "jpeg", "png", "gif", "webp",
    "avif", "heic", "mp4", "mkv", "avi", "mov", "webm", "mp3", "aac", "ogg", "flac", "opus", "pdf",
    "docx", "xlsx", "pptx", "dmg", "iso", "whl", "egg",
];

pub(super) const STRIPING_MIN_FILE_SIZE: u64 = 64 * 1024 * 1024;

fn should_compress(items: &[TransferItem]) -> bool {
    let (mut compressible, mut total) = (0u128, 0u128);
    for item in items {
        total += u128::from(item.size);
        let path_str = if item.is_upload {
            item.local_path.to_str().unwrap_or("")
        } else {
            &item.remote.path
        };
        let ext = std::path::Path::new(path_str)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default();
        let already_compressed = COMPRESSED_EXTENSIONS
            .iter()
            .any(|known| known.eq_ignore_ascii_case(ext));
        if !already_compressed {
            compressible += u128::from(item.size);
        }
    }
    total > 0 && compressible * 100 / total > 30
}

async fn transfer_data<T>(
    transfer: impl std::future::Future<Output = Result<T, BcmrError>>,
) -> Result<T, BcmrError> {
    tokio::select! {
        biased;
        _ = crate::core::interrupt::cancelled() => Err(crate::core::interrupt::error()),
        result = transfer => result,
    }
}

async fn transfer_on_worker(
    (index, item): (usize, TransferItem),
    slot: usize,
    progress: &ProgressHandle,
    opts: &remote::TransferOptions,
) -> (usize, usize, Result<(), BcmrError>) {
    let path = if item.is_upload {
        item.local_path.as_path()
    } else {
        std::path::Path::new(&item.remote.path)
    };
    let callbacks = remote::TransferCallbacks {
        on_progress: &|delta| progress.advance_worker(slot, delta, false),
        on_skip: &|delta| progress.advance_worker(slot, delta, true),
        on_new_file: &|_, size| progress.start_worker(slot, path, size),
    };
    let result = if item.is_upload {
        remote::upload_file(&item.local_path, &item.remote, callbacks, opts).await
    } else {
        transfer_data(remote::download_file(
            &item.remote,
            &item.local_path,
            callbacks,
            item.size,
            opts,
        ))
        .await
    };
    progress.finish_worker(slot);
    if result.is_ok() {
        progress.inc_items_processed();
    }
    (index, slot, result)
}

pub(super) async fn run_parallel_transfers(
    items: Vec<TransferItem>,
    parallel: usize,
    progress: ProgressHandle,
    opts: &remote::TransferOptions,
) -> Result<(), BcmrError> {
    use futures::stream::{FuturesUnordered, StreamExt};
    // Keep at most P futures alive, including when millions of files were
    // selected. No detached workers survive cancellation of the parent.
    let count = parallel
        .clamp(1, crate::core::MAX_PARALLELISM)
        .min(items.len());
    let mut pending = items.into_iter().enumerate();
    let mut active = FuturesUnordered::new();
    for (slot, item) in pending.by_ref().take(count).enumerate() {
        active.push(transfer_on_worker(item, slot, &progress, opts));
    }
    let mut failures = 0;
    let mut first: Option<(usize, BcmrError)> = None;
    while let Some((index, slot, result)) = active.next().await {
        if let Err(error) = result {
            failures += 1;
            if first.as_ref().is_none_or(|(previous, _)| index < *previous) {
                first = Some((index, error));
            }
        }
        // Allow active transfers to unwind and discard their private stages.
        if crate::core::interrupt::check().is_ok() {
            if let Some(next) = pending.next() {
                active.push(transfer_on_worker(next, slot, &progress, opts));
            }
        }
    }
    crate::core::interrupt::check()?;
    match first {
        None => Ok(()),
        Some((_, error)) if failures == 1 => Err(error),
        Some((_, error)) => Err(BcmrError::InvalidInput(format!(
            "{failures} transfers failed. First error: {error}"
        ))),
    }
}

pub(super) struct DirectoryTransfer {
    pub local_path: PathBuf,
    pub remote: RemotePath,
}

pub(super) struct TransferTreePlan {
    pub directories: Vec<DirectoryTransfer>,
    pub files: Vec<TransferItem>,
    pub total_size: u64,
}

fn add_transfer_size(total: &mut u64, size: u64) -> Result<()> {
    *total = total
        .checked_add(size)
        .ok_or_else(|| anyhow::anyhow!("declared transfer size exceeds u64"))?;
    Ok(())
}

fn target_path<'a>(upload: bool, local: &'a Path, remote: &'a RemotePath) -> &'a Path {
    if upload {
        Path::new(&remote.path)
    } else {
        local
    }
}

impl TransferTreePlan {
    fn validate_targets(
        &self,
        upload: bool,
        rules: crate::core::destination::NameRules,
    ) -> Result<()> {
        let dirs = self
            .directories
            .iter()
            .map(|entry| (target_path(upload, &entry.local_path, &entry.remote), true));
        let files = self
            .files
            .iter()
            .map(|entry| (target_path(upload, &entry.local_path, &entry.remote), false));
        crate::core::destination::validate_targets(dirs.chain(files), rules)?;
        Ok(())
    }

    fn new() -> Self {
        Self {
            directories: Vec::new(),
            files: Vec::new(),
            total_size: 0,
        }
    }

    fn push_file(&mut self, file: TransferItem) -> Result<()> {
        add_transfer_size(&mut self.total_size, file.size)?;
        self.files.push(file);
        Ok(())
    }
}

pub(super) fn collect_upload_plan(
    sources: &[PathBuf],
    destination: &RemotePath,
    recursive: bool,
    excludes: &[regex::Regex],
    can_replace: bool,
) -> Result<TransferTreePlan> {
    use crate::core::traversal;

    let selected: Vec<_> = sources
        .iter()
        .filter(|source| !traversal::is_copy_excluded(source, source, excludes))
        .collect();
    let multi_source = selected.len() > 1;
    let mut plan = TransferTreePlan::new();
    for source in selected {
        if source.to_str().is_none() {
            anyhow::bail!("non-UTF-8 source name cannot be transferred over SSH");
        }
        let remote = resolve_upload_remote(source, destination, multi_source);
        let metadata = source.metadata()?;
        if metadata.is_file() {
            plan.push_file(TransferItem {
                local_path: source.clone(),
                remote,
                size: metadata.len(),
                is_upload: true,
            })?;
        } else if metadata.is_dir() {
            if !recursive {
                anyhow::bail!(
                    "Source '{}' is a directory. Use -r flag for recursive copy.",
                    source.display()
                );
            }
            plan.directories.push(DirectoryTransfer {
                local_path: source.clone(),
                remote: remote.clone(),
            });
            for entry in traversal::copy_walk(source, true, 1, false, excludes) {
                let entry = entry?;
                let path = entry.path();
                let relative = path.strip_prefix(source)?;
                let metadata = entry.metadata()?;
                let relative = relative
                    .components()
                    .map(|component| component.as_os_str().to_str())
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| {
                        anyhow::anyhow!("non-UTF-8 filename cannot be transferred over SSH")
                    })?
                    .join("/");
                let target = remote.join(&relative);
                if metadata.is_dir() {
                    plan.directories.push(DirectoryTransfer {
                        local_path: path.to_path_buf(),
                        remote: target,
                    });
                } else if metadata.is_file() {
                    plan.push_file(TransferItem {
                        local_path: path.to_path_buf(),
                        remote: target,
                        size: metadata.len(),
                        is_upload: true,
                    })?;
                } else {
                    anyhow::bail!(
                        "Source '{}' is not a regular file or directory",
                        path.display()
                    );
                }
            }
        } else {
            anyhow::bail!(
                "Source '{}' is not a regular file or directory",
                source.display()
            );
        }
    }
    if multi_source || can_replace {
        plan.validate_targets(
            true,
            crate::core::destination::NameRules::remote(can_replace),
        )?;
    }
    Ok(plan)
}

pub(super) async fn collect_download_plan(
    sources: &[PathBuf],
    destination: &std::path::Path,
    recursive: bool,
    excludes: &[regex::Regex],
) -> Result<TransferTreePlan> {
    let mut plan = TransferTreePlan::new();
    for source in sources {
        let remote = parse_remote_path(&source.to_string_lossy()).ok_or_else(|| {
            anyhow::anyhow!("Mixed local/remote sources without remote destination")
        })?;
        let entries = remote::inventory_remote(&remote, false, excludes).await?;
        let Some(root) = entries.first() else {
            continue;
        };
        if root.is_dir && !recursive {
            anyhow::bail!(
                "Remote source '{}' is a directory. Use -r flag for recursive copy.",
                remote
            );
        }
        let local_base = resolve_download_local(&remote, destination)?;
        for entry in entries {
            let (local_path, entry_remote) = if entry.path.is_empty() {
                (local_base.clone(), remote.clone())
            } else {
                (
                    crate::core::destination::remote_entry_path(&local_base, &entry.path)?,
                    remote.join(&entry.path),
                )
            };
            if entry.link_target.is_some() {
                anyhow::bail!("dereferenced remote inventory contains a symbolic link");
            }
            if entry.is_dir {
                plan.directories.push(DirectoryTransfer {
                    local_path,
                    remote: entry_remote,
                });
            } else {
                plan.push_file(TransferItem {
                    local_path,
                    remote: entry_remote,
                    size: entry.size,
                    is_upload: false,
                })?;
            }
        }
    }
    plan.validate_targets(
        false,
        crate::core::destination::NameRules::local(destination),
    )?;
    Ok(plan)
}

pub(super) async fn preserve_directories(
    directories: &[DirectoryTransfer],
    upload: bool,
    sync: bool,
) -> Result<()> {
    for directory in directories.iter().rev() {
        if upload {
            remote::preserve_remote_attrs(&directory.local_path, &directory.remote).await?;
        } else {
            #[cfg(not(unix))]
            if sync {
                anyhow::bail!(
                    "--sync cannot guarantee durable local directory metadata on this platform"
                );
            }
            #[cfg(unix)]
            let handle = if sync {
                Some(
                    tokio::fs::File::open(&directory.local_path)
                        .await?
                        .into_std()
                        .await,
                )
            } else {
                None
            };
            remote::apply_remote_attrs_locally(&directory.remote, &directory.local_path).await?;
            #[cfg(unix)]
            if let Some(handle) = handle {
                tokio::task::spawn_blocking(move || {
                    crate::core::io::durable_sync_directory_handle_strict(&handle)
                })
                .await??;
            }
        }
    }
    Ok(())
}

pub(super) fn resolve_upload_remote(
    src: &std::path::Path,
    rdest: &RemotePath,
    multi_source: bool,
) -> RemotePath {
    if crate::commands::copy::copies_directory_contents(src) {
        rdest.clone()
    } else if multi_source || rdest.path == "." || rdest.path.ends_with('/') {
        rdest.join(&src.file_name().unwrap_or_default().to_string_lossy())
    } else {
        rdest.clone()
    }
}

pub(super) fn resolve_download_local(
    source: &RemotePath,
    dest: &std::path::Path,
) -> Result<PathBuf> {
    if crate::core::destination::local_is_directory(dest)? {
        if source.file_name() == "." {
            // An explicit source login-directory shorthand retains its
            // existing contents semantics; listing entries are still checked.
            return Ok(dest.to_path_buf());
        }
        Ok(crate::core::destination::remote_entry_path(
            dest,
            source.file_name(),
        )?)
    } else {
        Ok(dest.to_path_buf())
    }
}

pub async fn handle_remote_copy(
    args: &Commands,
    sources: &[std::path::PathBuf],
    dest: &std::path::Path,
    excludes: &[regex::Regex],
    selection: Option<&crate::app::move_cleanup::MoveCleanupPlan>,
) -> Result<()> {
    let dest_str = dest.to_string_lossy();
    let remote_dest_initial = parse_remote_path(&dest_str);
    let is_upload = remote_dest_initial.is_some();
    let preparing = if args.should_prompt_for_overwrite() {
        None
    } else {
        ProgressRunner::waiting("Preparing transfer")
    };

    if composite::required(sources, dest).await? {
        return composite::copy(args, sources, dest, excludes, selection, preparing).await;
    }

    if !is_upload {
        if sources
            .iter()
            .any(|source| parse_remote_path(&source.to_string_lossy()).is_none())
        {
            anyhow::bail!(
                "Mixed local/remote sources to a local destination are not supported. Copy them in separate commands."
            );
        }
        if sources.len() > 1 && !crate::core::destination::local_is_directory(dest)? {
            anyhow::bail!(
                "When downloading multiple sources, destination '{}' must be a directory (existing or ending in '/')",
                dest.display()
            );
        }
    }

    if let Some(ref rd) = remote_dest_initial {
        rd.reject_unsafe()?;
    }
    for src in sources {
        if let Some(rsrc) = parse_remote_path(&src.to_string_lossy()) {
            rsrc.reject_unsafe()?;
            continue;
        }
        if let Ok(md) = src.symlink_metadata() {
            if md.is_dir() && !args.is_recursive() {
                anyhow::bail!(
                    "Source '{}' is a directory. Use -r flag for recursive copy.",
                    src.display()
                );
            }
        }
    }

    let expanded_dest_buf: PathBuf = if let Some(mut rd) = remote_dest_initial.clone() {
        rd.expand_tilde().await?;
        PathBuf::from(rd.display())
    } else {
        dest.to_path_buf()
    };
    let mut expanded_sources: Vec<PathBuf> = Vec::with_capacity(sources.len());
    for src in sources {
        if let Some(mut rsrc) = parse_remote_path(&src.to_string_lossy()) {
            rsrc.expand_tilde().await?;
            expanded_sources.push(PathBuf::from(rsrc.display()));
        } else {
            expanded_sources.push(src.clone());
        }
    }
    let sources: &[PathBuf] = &expanded_sources;

    let expanded_dest_str = expanded_dest_buf.to_string_lossy();
    let expanded_remote_dest = parse_remote_path(&expanded_dest_str);
    let dest_buf: PathBuf = if let Some(ref rd) = expanded_remote_dest {
        let needs_dir_probe = !rd.path.ends_with('/') && rd.path != "." && !rd.path.is_empty();
        if needs_dir_probe && remote::remote_directory_probe(rd).await? {
            let mut probed = rd.clone();
            probed.path.push('/');
            PathBuf::from(probed.display())
        } else {
            expanded_dest_buf.clone()
        }
    } else {
        expanded_dest_buf.clone()
    };
    let dest: &std::path::Path = dest_buf.as_path();
    let dest_str = dest.to_string_lossy();
    let remote_dest = parse_remote_path(&dest_str);

    if let Some(remote) = &remote_dest {
        if sources.len() > 1 && remote.path != "." && !remote.path.ends_with('/') {
            anyhow::bail!(
                "When uploading multiple sources, destination '{}' must be a directory (existing or ending in '/')",
                remote
            );
        }
    }

    crate::core::interrupt::check()?;
    if args.is_no_deref() || matches!(args, Commands::Move { .. }) {
        return links::handle_link_copy(args, sources, dest, excludes, selection, preparing).await;
    }

    // Plan exactly once. Both overwrite approval and preflight fallback
    // refer to this selection, even when the remote tree changes meanwhile.
    let mut plan = if let Some(rdest) = remote_dest.as_ref() {
        collect_upload_plan(
            sources,
            rdest,
            args.is_recursive(),
            excludes,
            args.can_replace_target(),
        )?
    } else {
        collect_download_plan(sources, dest, args.is_recursive(), excludes).await?
    };
    preflight::confirm_remote_overwrites(
        args,
        is_upload,
        &plan.directories,
        plan.files.iter().map(|file| {
            (
                file.local_path.as_path(),
                &file.remote,
                endpoint::Kind::File,
            )
        }),
    )
    .await?;
    crate::core::interrupt::check()?;
    // Weight actual, selected bytes rather than the source directory's name.
    let compress = match CONFIG.scp.compression.to_lowercase().as_str() {
        "force" => true,
        "off" | "never" => false,
        _ => should_compress(&plan.files),
    };
    remote::set_ssh_compression(compress);

    let check_target = if let Some(ref rd) = remote_dest {
        rd.clone()
    } else {
        let src_str = sources[0].to_string_lossy();
        parse_remote_path(&src_str).ok_or_else(|| anyhow::anyhow!("No remote path found"))?
    };
    remote::validate_ssh_connection(&check_target).await?;
    drop(preparing);

    let parallel = args.get_parallel().unwrap_or(CONFIG.scp.parallel_transfers);
    let serve_parallel = parallel.max(1);

    let ssh_target = check_target.ssh_target();
    // A serve pool is bound to one host. Keep each source's original host on
    // mixed-host downloads rather than looking up every path on the first host.
    if !is_upload
        && sources.iter().any(|source| {
            parse_remote_path(&source.to_string_lossy())
                .is_some_and(|remote| remote.ssh_target() != ssh_target)
        })
    {
        return handle_remote_download(args, plan, dest, parallel).await;
    }
    let serve_result = if is_upload {
        handle_serve_upload(args, &mut plan, &ssh_target, serve_parallel).await
    } else {
        handle_serve_download(args, &mut plan, &ssh_target, serve_parallel).await
    };

    match serve_result {
        Ok(()) => return Ok(()),
        Err(e) => {
            if !serve::allows_legacy_fallback(&e) {
                return Err(e);
            }
            if !args.is_dry_run() && !serve::unsupported_operation(&e) {
                if args.is_sync() && is_upload {
                    return Err(e.context("--sync requires native serve publication. Legacy SSH cannot guarantee remote durability"));
                }
                report_fallback(
                    args,
                    "serve_unavailable",
                    "Remote serve unavailable. Using SSH shell transfers.",
                );
            } else if !args.is_dry_run() {
                crate::ui::operation::record_fallback("serve_operation_unsupported");
            }
        }
    }

    if let Some(ref rdest) = remote_dest {
        handle_remote_upload(args, plan, rdest, parallel).await
    } else {
        handle_remote_download(args, plan, dest, parallel).await
    }
}
