//! Link-preserving copy supplements ordinary payload transfer with SSH link
//! operations. A link target is always data and is never sent as shell code.
use super::{preserve_directories, progress_mode, transfer_options_from_cli, DirectoryTransfer};
use crate::cli::Commands;
use crate::commands::copy::{create_symlink_replacing, SymlinkKind};
use crate::core::interrupt;
use crate::core::remote::move_delivery::{self, Content, Target};
use crate::core::remote::{self, parse_remote_path, RemotePath};
use crate::core::traversal;
use crate::ui::runner::ProgressRunner;
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

enum Leaf {
    File {
        local: PathBuf,
        remote: RemotePath,
        size: u64,
    },
    Link {
        local: PathBuf,
        remote: RemotePath,
        target: String,
        kind: SymlinkKind,
    },
}

fn remote_child(root: &RemotePath, relative: &str) -> RemotePath {
    if relative.is_empty() {
        root.clone()
    } else {
        root.join(relative)
    }
}

fn local_child(root: &Path, relative: &str) -> Result<PathBuf> {
    if relative.is_empty() {
        Ok(root.to_path_buf())
    } else {
        Ok(crate::core::destination::remote_entry_path(root, relative)?)
    }
}

fn source_relative(root: &Path, path: &Path) -> Result<String> {
    Ok(path
        .strip_prefix(root)?
        .components()
        .map(|part| {
            part.as_os_str().to_str().ok_or_else(|| {
                anyhow::anyhow!("non-UTF-8 source path cannot be transferred over SSH")
            })
        })
        .collect::<Result<Vec<_>>>()?
        .join("/"))
}

#[cfg(windows)]
pub(super) fn local_link_kind(metadata: &std::fs::Metadata) -> SymlinkKind {
    use std::os::windows::fs::MetadataExt;
    crate::commands::copy::windows_symlink_kind_from_attributes(metadata.file_attributes())
}

#[cfg(not(windows))]
pub(super) fn local_link_kind(_metadata: &std::fs::Metadata) -> SymlinkKind {
    SymlinkKind::File
}

/// The caller resolves tilde and container intent. Confirm overwrites here
/// against the same link-aware inventory used for publication.
pub(super) async fn handle_link_copy(
    args: &Commands,
    sources: &[PathBuf],
    dest: &Path,
    excludes: &[regex::Regex],
    selection: Option<&crate::app::move_cleanup::MoveCleanupPlan>,
    preparing: Option<ProgressRunner>,
) -> Result<()> {
    interrupt::check()?;
    let remote_dest = parse_remote_path(&dest.to_string_lossy());
    let upload = remote_dest.is_some();
    let moving = matches!(args, Commands::Move { .. });
    let mut directories = Vec::<DirectoryTransfer>::new();
    let mut leaves = Vec::<Leaf>::new();

    if let Some(destination) = &remote_dest {
        let inventory = selection.map(|plan| plan.local_inventory()).transpose()?;
        let selected = sources
            .iter()
            .filter(|source| !traversal::is_copy_excluded(source, source, excludes))
            .collect::<Vec<_>>();
        let multi = selected.len() > 1;
        for source in selected {
            interrupt::check()?;
            if parse_remote_path(&source.to_string_lossy()).is_some() {
                bail!("remote-to-remote transfers are not supported");
            }
            let target = super::resolve_upload_remote(source, destination, multi);
            for entry in traversal::transfer_walk(
                source,
                args.is_recursive(),
                false,
                true,
                excludes,
                inventory.as_ref(),
            ) {
                interrupt::check()?;
                let entry = entry?;
                let path = entry.path();
                let relative = source_relative(source, path)?;
                let remote = remote_child(&target, &relative);
                let metadata = entry.metadata()?;
                if metadata.is_dir() {
                    if !args.is_recursive() {
                        bail!(
                            "Source '{}' is a directory. Use -r flag for recursive copy.",
                            source.display()
                        );
                    }
                    directories.push(DirectoryTransfer {
                        local_path: path.to_path_buf(),
                        remote,
                    });
                } else if metadata.file_type().is_symlink() {
                    let link_target = std::fs::read_link(path)?;
                    let link_target = link_target
                        .to_str()
                        .ok_or_else(|| {
                            anyhow::anyhow!("non-UTF-8 link target cannot be transferred over SSH")
                        })?
                        .to_owned();
                    leaves.push(Leaf::Link {
                        local: path.to_path_buf(),
                        remote,
                        target: link_target,
                        kind: local_link_kind(&metadata),
                    });
                } else if metadata.is_file() {
                    leaves.push(Leaf::File {
                        local: path.to_path_buf(),
                        remote,
                        size: metadata.len(),
                    });
                } else {
                    bail!("unsupported source entry '{}'", path.display());
                }
            }
        }
    } else {
        for source in sources {
            interrupt::check()?;
            let remote = parse_remote_path(&source.to_string_lossy())
                .ok_or_else(|| anyhow::anyhow!("mixed local/remote sources are not supported"))?;
            let inventory = crate::app::move_cleanup::MoveCleanupPlan::remote_inventory(
                selection, &remote, true, excludes,
            )
            .await?;
            let Some(root) = inventory.first() else {
                continue;
            };
            if root.is_dir && !args.is_recursive() {
                bail!(
                    "Remote source '{}' is a directory. Use -r flag for recursive copy.",
                    remote
                );
            }
            let target = super::resolve_download_local(&remote, dest)?;
            for entry in inventory {
                interrupt::check()?;
                let local = local_child(&target, &entry.path)?;
                let remote = remote_child(&remote, &entry.path);
                if let Some(link_target) = entry.link_target {
                    // POSIX links have no intrinsic file/directory kind. On
                    // Windows, detect a live directory target for its API.
                    let kind = if cfg!(windows) && remote::remote_directory_probe(&remote).await? {
                        SymlinkKind::Directory
                    } else {
                        SymlinkKind::File
                    };
                    leaves.push(Leaf::Link {
                        local,
                        remote,
                        target: link_target,
                        kind,
                    });
                } else if entry.is_dir {
                    directories.push(DirectoryTransfer {
                        local_path: local,
                        remote,
                    });
                } else {
                    leaves.push(Leaf::File {
                        local,
                        remote,
                        size: entry.size,
                    });
                }
            }
        }
    }

    if !upload || sources.len() > 1 || args.can_replace_target() {
        use crate::core::destination::NameRules;
        let rules = if upload {
            NameRules::remote(args.can_replace_target())
        } else {
            NameRules::local(dest)
        };
        let dirs = directories.iter().map(|entry| {
            (
                super::target_path(upload, &entry.local_path, &entry.remote),
                true,
            )
        });
        let files = leaves.iter().map(|leaf| match leaf {
            Leaf::Link { local, remote, .. } | Leaf::File { local, remote, .. } => {
                (super::target_path(upload, local, remote), false)
            }
        });
        crate::core::destination::validate_targets(dirs.chain(files), rules)?;
    }

    use super::endpoint::Kind;
    super::preflight::confirm_remote_overwrites(
        args,
        upload,
        &directories,
        leaves.iter().map(|leaf| match leaf {
            Leaf::File { local, remote, .. } => (local.as_path(), remote, Kind::File),
            Leaf::Link { local, remote, .. } => (local.as_path(), remote, Kind::Link),
        }),
    )
    .await?;

    if moving && args.is_preserve() {
        use super::endpoint::Endpoint;
        for directory in &directories {
            let source = if upload {
                Endpoint::Local(directory.local_path.clone())
            } else {
                Endpoint::Ssh(directory.remote.clone())
            };
            let mode = source.metadata().await?.mode;
            if mode & 0o100 == 0 {
                bail!("cannot validate final move destination with preserved directory permissions {mode:o} for '{}'; use copy -p and review source removal separately",source.display());
            }
        }
        for leaf in &leaves {
            if let Leaf::File { local, remote, .. } = leaf {
                let source = if upload {
                    Endpoint::Local(local.clone())
                } else {
                    Endpoint::Ssh(remote.clone())
                };
                let mode = source.metadata().await?.mode;
                if mode & 0o400 == 0 {
                    bail!("cannot validate final move destination with preserved permissions {mode:o} for '{}'; use copy -p and review source removal separately",source.display());
                }
            }
        }
    }
    for leaf in &leaves {
        if let Leaf::Link {
            local,
            remote,
            target,
            kind,
        } = leaf
        {
            use super::endpoint::Endpoint;
            let local = Endpoint::Local(local.clone());
            let remote = Endpoint::Ssh(remote.clone());
            let (source, destination) = if upload {
                (local, remote)
            } else {
                (remote, local)
            };
            super::composite::validate_link_plan(
                source,
                destination,
                target.clone(),
                *kind,
                moving,
                args.is_force() || args.is_resume() || args.is_append() || args.is_strict(),
            )
            .await?;
        }
    }
    interrupt::check()?;
    drop(preparing);
    crate::ui::operation::set_backend("ssh");
    if args.is_dry_run() {
        if crate::config::is_json_mode() {
            super::emit_tree_plan(&directories, &[], upload)?;
            for leaf in &leaves {
                match leaf {
                    Leaf::File {
                        local,
                        remote,
                        size,
                    } => super::emit_transfer_plan(local, remote, upload, "file", Some(*size))?,
                    Leaf::Link { local, remote, .. } => {
                        super::emit_transfer_plan(local, remote, upload, "symlink", None)?
                    }
                }
            }
            return Ok(());
        }
        use crate::ui::utils::{terminal_path, terminal_text};
        for directory in &directories {
            println!(
                "Dry-run: would create directory {}",
                if upload {
                    terminal_text(&directory.remote.display()).into_owned()
                } else {
                    terminal_path(&directory.local_path).into_owned()
                }
            );
        }
        for leaf in &leaves {
            match leaf {
                Leaf::File { local, remote, .. } => println!(
                    "Dry-run: would copy {} -> {}",
                    if upload {
                        terminal_path(local).into_owned()
                    } else {
                        terminal_text(&remote.display()).into_owned()
                    },
                    if upload {
                        terminal_text(&remote.display()).into_owned()
                    } else {
                        terminal_path(local).into_owned()
                    }
                ),
                Leaf::Link {
                    local,
                    remote,
                    target,
                    ..
                } => println!(
                    "Dry-run: would preserve symbolic link {} -> {:?}",
                    if upload {
                        terminal_text(&remote.display()).into_owned()
                    } else {
                        terminal_path(local).into_owned()
                    },
                    target
                ),
            }
        }
        return Ok(());
    }

    if directories.is_empty() && leaves.is_empty() {
        return Ok(());
    }
    if args.use_direct_tcp() {
        bail!("--direct direct is not supported for link-preserving remote transfers; use --direct ssh");
    }
    if upload && args.is_sync() {
        bail!("--sync cannot guarantee durable remote namespace publication for link-preserving uploads; refusing before transfer");
    }
    #[cfg(not(unix))]
    if args.is_sync() {
        bail!("--sync cannot guarantee durable local namespace publication on this platform; refusing before transfer");
    }

    let total = leaves.iter().try_fold(0u64, |total, leaf| match leaf {
        Leaf::File { size, .. } => total
            .checked_add(*size)
            .ok_or_else(|| anyhow::anyhow!("selected source size exceeds u64")),
        Leaf::Link { .. } => Ok(total),
    })?;
    let runner = ProgressRunner::new_without_signal_handler(
        total,
        progress_mode(args),
        args.is_quiet(),
        crate::config::is_json_mode(),
    )?;
    runner.set_operation_type(if upload { "Uploading" } else { "Downloading" });
    runner.set_total_items(leaves.len());
    if leaves.iter().any(|leaf| matches!(leaf, Leaf::Link { .. })) {
        runner.includes_links();
    }
    runner.set_files_found(leaves.len() as u64);
    runner.set_verify_mode(
        args.is_verify() && leaves.iter().any(|leaf| matches!(leaf, Leaf::File { .. })),
    );
    let result = async {
        interrupt::check()?;
        if upload {
            remote::ensure_remote_directories(
                &directories
                    .iter()
                    .map(|directory| directory.remote.clone())
                    .collect::<Vec<_>>(),
            )
            .await?;
        } else {
            for directory in &directories {
                interrupt::check()?;
                if args.is_sync() {
                    crate::core::io::create_dir_all_durable_async(&directory.local_path).await?;
                } else {
                    tokio::fs::create_dir_all(&directory.local_path).await?;
                }
            }
        }
        let options = transfer_options_from_cli(args);
        for leaf in leaves {
            interrupt::check()?;
            if !upload && args.is_sync() {
                let local = match &leaf {
                    Leaf::File { local, .. } | Leaf::Link { local, .. } => local,
                };
                if let Some(parent) = local
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                {
                    crate::core::io::create_dir_all_durable_async(parent).await?;
                }
            }
            let progress = runner.inc_callback();
            let skip = runner.skip_callback();
            let file = runner.file_callback();
            match leaf {
                Leaf::File {
                    local,
                    remote,
                    size,
                } => {
                    let callbacks = remote::TransferCallbacks {
                        on_progress: &progress,
                        on_skip: &skip,
                        on_new_file: &file,
                    };
                    if upload {
                        remote::upload_file(&local, &remote, callbacks, &options).await?;
                        if moving {
                            // Source ctime/identity remains guarded by the
                            // captured local manifest. Validate these expected
                            // bytes at the remote destination after quarantine.
                            let hash = move_delivery::local_delivery_hash(&local, false).await?;
                            move_delivery::remember_local(
                                &local,
                                Target::Remote(remote),
                                Content::File(hash),
                                args.is_preserve(),
                            )?;
                        }
                    } else {
                        remote::download_file(&remote, &local, callbacks, size, &options).await?;
                        if moving {
                            let hash =
                                move_delivery::local_delivery_hash(&local, args.is_preserve())
                                    .await?;
                            move_delivery::remember(
                                &remote,
                                Target::Local(local),
                                Content::File(hash),
                                args.is_preserve(),
                            );
                        }
                    }
                }
                Leaf::Link {
                    local,
                    remote,
                    target,
                    kind,
                } => {
                    if upload {
                        if let Some((parent, _)) = remote.path.rsplit_once('/') {
                            if !parent.is_empty() {
                                remote::ensure_remote_directories(&[RemotePath {
                                    path: parent.to_owned(),
                                    ..remote.clone()
                                }])
                                .await?;
                            }
                        }
                        remote::create_remote_symlink(&remote, &target, args.is_force()).await?;
                        if moving {
                            move_delivery::remember_local(
                                &local,
                                Target::Remote(remote),
                                Content::Link(target.into_bytes()),
                                args.is_preserve(),
                            )?;
                        }
                    } else {
                        if !args.is_sync() {
                            if let Some(parent) = local.parent() {
                                tokio::fs::create_dir_all(parent).await?;
                            }
                        }
                        create_symlink_replacing(
                            &local,
                            Path::new(&target),
                            kind,
                            args.is_force(),
                            args.is_sync(),
                            &args.get_test_mode(),
                        )
                        .await?;
                        if moving {
                            let target = tokio::fs::read_link(&local).await?;
                            move_delivery::remember(
                                &remote,
                                Target::Local(local),
                                Content::Link(target.as_os_str().as_encoded_bytes().to_vec()),
                                args.is_preserve(),
                            );
                        }
                    }
                }
            }
            runner.inc_items_processed();
            interrupt::check()?;
        }
        if args.is_preserve() {
            interrupt::check()?;
            preserve_directories(&directories, upload, args.is_sync()).await?;
        }
        interrupt::check()?;
        Ok::<(), anyhow::Error>(())
    }
    .await;
    match result {
        Ok(()) => {
            crate::ui::operation::record_directories(directories.len());
            runner.finish_ok()?;
            interrupt::check().map_err(Into::into)
        }
        Err(error) => {
            let error = interrupt::check()
                .err()
                .map(anyhow::Error::from)
                .unwrap_or(error);
            runner.finish_with_error(&error.to_string());
            Err(error)
        }
    }
}
