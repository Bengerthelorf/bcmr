use super::{
    preserve_directories, progress_mode, run_parallel_transfers, transfer_data,
    transfer_options_from_cli, TransferTreePlan,
};
use crate::cli::Commands;
use crate::core::remote::{self, RemotePath};
use crate::ui::runner::ProgressRunner;
use crate::ui::utils::{format_bytes, terminal_path, terminal_text};
use anyhow::{bail, Result};

pub(super) async fn handle_remote_upload(
    args: &Commands,
    plan: TransferTreePlan,
    rdest: &RemotePath,
    parallel: usize,
) -> Result<()> {
    crate::ui::operation::set_backend("ssh");
    crate::core::interrupt::check()?;
    if args.is_dry_run() {
        if crate::config::is_json_mode() {
            return super::emit_tree_plan(&plan.directories, &plan.files, true);
        }
        println!(
            "Dry-run: would upload {} to {}",
            format_bytes(plan.total_size as f64),
            terminal_text(&rdest.display())
        );
        for directory in &plan.directories {
            println!(
                "  {} -> {} (DIR)",
                terminal_path(&directory.local_path),
                terminal_text(&directory.remote.display())
            );
        }
        for item in &plan.files {
            println!(
                "  {} -> {}",
                terminal_path(&item.local_path),
                terminal_text(&item.remote.display())
            );
        }
        return Ok(());
    }
    if plan.files.is_empty() && plan.directories.is_empty() {
        return Ok(());
    }
    if args.is_sync() {
        bail!("--sync cannot guarantee durable remote namespace publication through legacy SSH; refusing before transfer");
    }

    let opts = transfer_options_from_cli(args);
    crate::core::interrupt::check()?;
    let runner = ProgressRunner::new_without_signal_handler(
        plan.total_size,
        progress_mode(args),
        args.is_quiet(),
        crate::config::is_json_mode(),
    )?;
    runner.set_operation_type("Uploading");
    runner.set_total_items(plan.files.len());
    runner.set_files_found(plan.files.len() as u64);
    runner.set_verify_mode(args.is_verify() && !plan.files.is_empty());
    let parallel = parallel.min(plan.files.len());

    let directories: Vec<_> = plan.directories.iter().map(|d| d.remote.clone()).collect();
    remote::ensure_remote_directories(&directories).await?;
    if parallel > 1 {
        runner.set_parallel_mode(parallel);
        run_parallel_transfers(plan.files, parallel, runner.handle(), &opts).await?;
    } else {
        for item in &plan.files {
            crate::core::interrupt::check()?;
            remote::upload_file(
                &item.local_path,
                &item.remote,
                remote::TransferCallbacks {
                    on_progress: &runner.inc_callback(),
                    on_skip: &runner.skip_callback(),
                    on_new_file: &runner.file_callback(),
                },
                &opts,
            )
            .await?;
            runner.inc_items_processed();
        }
    }
    if args.is_preserve() {
        preserve_directories(&plan.directories, true, args.is_sync()).await?;
    }
    crate::ui::operation::record_directories(plan.directories.len());
    runner.finish_ok()
}

pub(super) async fn handle_remote_download(
    args: &Commands,
    plan: TransferTreePlan,
    dest_local: &std::path::Path,
    parallel: usize,
) -> Result<()> {
    crate::ui::operation::set_backend("ssh");
    crate::core::interrupt::check()?;
    if args.is_dry_run() {
        if crate::config::is_json_mode() {
            return super::emit_tree_plan(&plan.directories, &plan.files, false);
        }
        println!(
            "Dry-run: would download {} to {}",
            format_bytes(plan.total_size as f64),
            terminal_path(dest_local)
        );
        for directory in &plan.directories {
            println!(
                "  {} -> {} (DIR)",
                terminal_text(&directory.remote.display()),
                terminal_path(&directory.local_path)
            );
        }
        for item in &plan.files {
            println!(
                "  {} -> {}",
                terminal_text(&item.remote.display()),
                terminal_path(&item.local_path)
            );
        }
        return Ok(());
    }
    if plan.files.is_empty() && plan.directories.is_empty() {
        return Ok(());
    }
    #[cfg(not(unix))]
    if args.is_sync() {
        bail!("--sync cannot guarantee durable local namespace publication on this platform; refusing before transfer");
    }

    let opts = transfer_options_from_cli(args);
    crate::core::interrupt::check()?;
    let runner = ProgressRunner::new_without_signal_handler(
        plan.total_size,
        progress_mode(args),
        args.is_quiet(),
        crate::config::is_json_mode(),
    )?;
    runner.set_operation_type("Downloading");
    runner.set_total_items(plan.files.len());
    runner.set_files_found(plan.files.len() as u64);
    runner.set_verify_mode(args.is_verify() && !plan.files.is_empty());
    let parallel = parallel.min(plan.files.len());

    for directory in &plan.directories {
        crate::core::interrupt::check()?;
        if args.is_sync() {
            crate::core::io::create_dir_all_durable_async(&directory.local_path).await?;
        } else {
            tokio::fs::create_dir_all(&directory.local_path).await?;
        }
    }
    if parallel > 1 {
        runner.set_parallel_mode(parallel);
        run_parallel_transfers(plan.files, parallel, runner.handle(), &opts).await?;
    } else {
        for item in &plan.files {
            transfer_data(remote::download_file(
                &item.remote,
                &item.local_path,
                remote::TransferCallbacks {
                    on_progress: &runner.inc_callback(),
                    on_skip: &runner.skip_callback(),
                    on_new_file: &runner.file_callback(),
                },
                item.size,
                &opts,
            ))
            .await?;
            runner.inc_items_processed();
        }
    }
    crate::core::interrupt::check()?;
    if args.is_preserve() {
        preserve_directories(&plan.directories, false, args.is_sync()).await?;
    }
    crate::ui::operation::record_directories(plan.directories.len());
    runner.finish_ok()
}
