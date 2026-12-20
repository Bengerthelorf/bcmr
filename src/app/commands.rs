use crate::app::prompts::{confirm_removal, first_display_name};
use crate::app::runners::{resume_or_new_runner, start_scanning_runner};
use crate::cli::Commands;
use crate::commands;
use crate::commands::remote_copy::{handle_remote_copy, progress_mode};
use crate::config::is_json_mode;
use crate::core::error::BcmrError;
use crate::output;
use crate::ui::runner::ProgressRunner;
use crate::ui::utils::format_bytes;
use crate::ui::utils::{terminal_path, terminal_text};
use anyhow::{bail, Result};

#[cfg(unix)]
fn validate_source_kind(src: &std::path::Path, no_deref: bool) -> Result<()> {
    use crate::core::remote::parse_remote_path;
    use std::os::unix::fs::FileTypeExt;

    if parse_remote_path(&src.to_string_lossy()).is_some() {
        return Ok(());
    }
    let md = match if no_deref {
        src.symlink_metadata()
    } else {
        src.metadata()
    } {
        Ok(m) => m,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(BcmrError::SourceNotFound(src.to_path_buf()).into());
        }
        Err(error) => return Err(error.into()),
    };
    let ft = md.file_type();
    if no_deref && ft.is_symlink() {
        return Ok(());
    }
    if ft.is_file() || ft.is_dir() {
        return Ok(());
    }
    let kind = if ft.is_fifo() {
        "FIFO (named pipe)"
    } else if ft.is_socket() {
        "socket"
    } else if ft.is_block_device() {
        "block device"
    } else if ft.is_char_device() {
        "character device"
    } else {
        "non-regular file"
    };
    let hint = if src.to_str() == Some("/dev/null") {
        "\nTo clear a remote file, use: : > /tmp/empty && bcmr copy /tmp/empty <dest>"
    } else {
        ""
    };
    bail!(
        "Source '{}' is a {}; bcmr copy supports only regular files and directories.{}",
        src.display(),
        kind,
        hint
    );
}

#[cfg(not(unix))]
fn validate_source_kind(src: &std::path::Path, no_deref: bool) -> Result<()> {
    if crate::core::remote::parse_remote_path(&src.to_string_lossy()).is_none() {
        if no_deref {
            src.symlink_metadata()?;
        } else {
            src.metadata()?;
        }
    }
    Ok(())
}

fn source_basename(src: &std::path::Path) -> Option<std::path::PathBuf> {
    use crate::core::remote::parse_remote_path;
    let s = src.to_string_lossy();
    if let Some(rsrc) = parse_remote_path(&s) {
        let name = rsrc.file_name();
        (!name.is_empty() && name != ".").then(|| std::path::PathBuf::from(name))
    } else if commands::copy::copies_directory_contents(src) {
        None
    } else {
        // Local glob expansion may yield names that cannot be expressed
        // in UTF-8. Dropping them here bypasses the native move guard.
        src.file_name().map(std::path::PathBuf::from)
    }
}

fn check_source_collisions(
    sources: &[std::path::PathBuf],
    dest: &std::path::Path,
    args: &Commands,
) -> Result<()> {
    use crate::core::destination::NameRules;
    use std::collections::BTreeMap;
    if sources.len() < 2 {
        return Ok(());
    }
    let rules = if crate::core::remote::parse_remote_path(&dest.to_string_lossy()).is_some() {
        NameRules::remote(args.can_replace_target())
    } else {
        NameRules::local(dest)
    };
    let mut groups: BTreeMap<std::path::PathBuf, Vec<&std::path::Path>> = BTreeMap::new();
    for src in sources {
        if let Some(name) = source_basename(src) {
            groups
                .entry(rules.path_key(&name).into_owned())
                .or_default()
                .push(src.as_path());
        }
    }
    let collisions: Vec<_> = groups.iter().filter(|(_, v)| v.len() > 1).collect();
    if collisions.is_empty() {
        return Ok(());
    }
    let mut msg = String::from(
        "Multiple sources collide on basename at destination — last writer would silently win:\n",
    );
    for (name, paths) in &collisions {
        msg.push_str(&format!("  '{}' from:\n", name.display()));
        for p in *paths {
            msg.push_str(&format!("    {}\n", p.display()));
        }
    }
    if matches!(args, Commands::Move { .. }) {
        msg.push_str("Move sources must have distinct destination names, including with --force: cleanup cannot remove a source whose bytes were replaced by another source.");
    } else {
        msg.push_str("Copy each source to a distinct destination. --force only replaces existing files, it cannot choose between multiple sources.");
    }
    Err(BcmrError::InvalidInput(msg).into())
}

// Validate the entire fan-out before the first target can be published or
// a job submitted. A forced layout cannot be promised on a remote stream.
pub(crate) fn validate_transfer_modes(command: &Commands) -> Result<()> {
    let Some(args) = command.copy_move_args() else {
        return Ok(());
    };
    let defaults = &crate::config::CONFIG.copy;
    for (name, requested, default) in [
        ("reflink", command.get_reflink_mode(), &defaults.reflink),
        ("sparse", command.get_sparse_mode(), &defaults.sparse),
    ] {
        let mode = requested.as_deref().unwrap_or(default);
        if !crate::config::valid_copy_mode(mode) {
            bail!(BcmrError::InvalidInput(format!(
                "Invalid {name} mode '{mode}'. Supported modes: force, disable, never, auto."
            )));
        }
        if mode.eq_ignore_ascii_case("force")
            && args.paths.iter().chain(&args.to).any(|path| {
                crate::core::remote::parse_remote_path(&path.to_string_lossy()).is_some()
            })
        {
            let prefix = if requested.is_some() { "--" } else { "copy." };
            bail!(BcmrError::InvalidInput(format!(
                "{prefix}{name}=force requires a local copy. Remote streams cannot guarantee this layout"
            )));
        }
    }
    commands::copy::validate_layout(command)?;
    Ok(())
}

fn reject_dash_sentinel(cm: &crate::cli::CopyMoveArgs) -> Result<()> {
    for p in cm.paths.iter().chain(cm.to.iter()) {
        if p.as_os_str() == "-" {
            bail!(
                "bcmr does not support stdin/stdout pipes via '-'. \
                 Use a regular file path or '/dev/stdin' / '/dev/stdout'."
            );
        }
    }
    Ok(())
}

pub(crate) async fn handle_copy_command(args: &Commands) -> Result<()> {
    let cm = args
        .copy_move_args()
        .ok_or_else(|| anyhow::anyhow!("copy requires copy/move args"))?;

    reject_dash_sentinel(cm)?;

    if cm.to.is_empty() {
        if cm.paths.len() < 2 {
            bail!(BcmrError::InvalidInput(
                "missing destination — pass at least <SRC> <DEST> or use --to <DEST>".into()
            ));
        }
        return handle_copy_one(args, None, None).await;
    }

    let mut failures = 0usize;
    for (index, dest) in cm.to.iter().enumerate() {
        if !is_json_mode() && !args.is_quiet() && !crate::ui::operation::live() {
            eprintln!("→ copying to {}", terminal_path(dest));
        }
        crate::ui::operation::start_target(index);
        let result = handle_copy_one(args, Some(dest), None).await;
        if is_json_mode() {
            crate::ui::json::emit_target(index, dest, result.as_ref().err())?;
        }
        if let Err(e) = result {
            crate::core::interrupt::check()?;
            failures += 1;
            if !is_json_mode() {
                eprintln!(
                    "Error copying to {}: {}",
                    terminal_path(dest),
                    terminal_text(&e.to_string())
                );
            }
        }
    }
    if failures > 0 {
        bail!("{} of {} fan-out targets failed", failures, cm.to.len());
    }
    Ok(())
}

fn select_transfer_sources(
    sources: &[std::path::PathBuf],
    excludes: &[regex::Regex],
) -> Vec<std::path::PathBuf> {
    sources
        .iter()
        .filter(|source| {
            if let Some(remote) = crate::core::remote::parse_remote_path(&source.to_string_lossy())
            {
                !crate::core::traversal::is_remote_entry_excluded(&remote.path, "", excludes)
            } else {
                !crate::core::traversal::is_copy_excluded(source, source, excludes)
            }
        })
        .cloned()
        .collect()
}

async fn handle_copy_one(
    args: &Commands,
    dest_override: Option<&std::path::Path>,
    cleanup: Option<&mut crate::app::move_cleanup::MoveCleanupPlan>,
) -> Result<()> {
    use crate::core::remote::parse_remote_path;
    crate::core::interrupt::check()?;

    let excludes = args.compile_excludes()?;
    let (sources, dest_buf): (&[std::path::PathBuf], std::path::PathBuf) = match dest_override {
        Some(d) => {
            let s = args
                .copy_move_args()
                .map(|a| a.paths.as_slice())
                .unwrap_or(&[]);
            (s, d.to_path_buf())
        }
        None => {
            let (s, d) = args.get_sources_and_dest().map_err(anyhow::Error::msg)?;
            (s, d.clone())
        }
    };
    let dest: &std::path::Path = dest_buf.as_path();
    let selected_sources = select_transfer_sources(sources, &excludes);
    let sources = selected_sources.as_slice();
    if sources.is_empty() {
        return Ok(());
    }
    let preserve_links = args.is_no_deref() || matches!(args, Commands::Move { .. });

    for src in sources {
        validate_source_kind(src, preserve_links)?;
    }

    check_source_collisions(sources, dest, args)?;

    let dest_str = dest.to_string_lossy();
    let remote_dest = parse_remote_path(&dest_str);
    let any_remote_source = sources
        .iter()
        .any(|s| parse_remote_path(&s.to_string_lossy()).is_some());

    if remote_dest.is_some() || any_remote_source {
        return handle_remote_copy(args, sources, dest, &excludes, cleanup.as_deref()).await;
    }

    crate::ui::operation::set_backend("local");
    crate::ui::operation::observe_local_pair(sources, dest);
    if !args.is_recursive() {
        let verb = if matches!(args, Commands::Move { .. }) {
            "move"
        } else {
            "copy"
        };
        for src in sources {
            if let Ok(md) = src.symlink_metadata() {
                if md.is_dir() {
                    bail!(
                        "Source '{}' is a directory. Use -r flag for recursive {}.",
                        src.display(),
                        verb
                    );
                }
            }
        }
    }

    if sources.len() > 1 && !crate::core::destination::local_is_directory(dest)? {
        bail!(
            "When copying multiple sources, destination '{}' must be an existing directory or end with a directory separator",
            dest.display()
        );
    }

    let needs_overwrite_prompt = args.is_force() && args.should_prompt_for_overwrite();

    // Contents operands can overlap other sources below their basenames.
    // Validate their full mapping before allowing any concurrent writers.
    let merging = sources.len() > 1
        && sources
            .iter()
            .any(|src| commands::copy::copies_directory_contents(src));
    // A tree from a different volume can have names that alias on this
    // destination. Resolve all such aliases before an overwriting pipeline.
    let check_names = args.is_recursive()
        && args.can_replace_target()
        && crate::core::destination::NameRules::local(dest)
            != crate::core::destination::NameRules::Exact;
    if needs_overwrite_prompt || args.is_dry_run() || merging || check_names || cleanup.is_some() {
        let first_display = first_display_name(sources);
        let early = if !args.is_dry_run() {
            start_scanning_runner(args, "Copying", first_display.as_deref())?
        } else {
            None
        };

        let plan = match commands::copy::plan_copy(
            sources,
            dest,
            args.is_recursive(),
            preserve_links,
            &excludes,
            cleanup
                .as_deref()
                .map(|plan| plan.local_inventory())
                .transpose()?,
        )
        .await
        {
            Ok(p) => p,
            Err(e) => {
                if let Some(r) = early {
                    r.finish_with_error(&e.to_string());
                }
                return Err(e.into());
            }
        };

        let approval = (needs_overwrite_prompt && !args.is_dry_run())
            .then(|| plan.confirm_overwrites())
            .transpose()?;

        if args.is_dry_run() {
            if !is_json_mode() {
                println!("DRY RUN MODE: No changes will be made.\n");
            }
            commands::copy::dry_run_plan(&plan, args)?;
            if !is_json_mode() {
                println!(
                    "\nSummary: {} source{}, {}",
                    sources.len(),
                    if sources.len() == 1 { "" } else { "s" },
                    format_bytes(plan.total_size as f64)
                );
            }
            return Ok(());
        }

        crate::core::interrupt::check()?;
        let runner = resume_or_new_runner(
            early,
            args,
            "Copying",
            first_display.as_deref(),
            plan.total_size,
            args.is_quiet(),
        )?;

        let result = commands::copy::execute_plan(
            &plan,
            args,
            &runner,
            cleanup.map(|plan| plan.local_mut()),
            approval.as_ref(),
        )
        .await;

        if let Err(e) = result {
            return runner.finish_err(e.into());
        }

        runner.finish_ok()
    } else {
        let runner = ProgressRunner::new(
            0,
            progress_mode(args),
            args.is_quiet(),
            is_json_mode(),
            crate::core::cleanup::cleanup_partial_files,
        )?;

        runner.set_operation_type("Copying");
        runner.set_scanning(true);
        runner.set_verify_mode(args.is_verify());
        if let Some(first) = sources.first() {
            let display_name = first.file_name().unwrap_or_default().to_string_lossy();
            runner.set_current_file(&display_name, 0);
        }

        let result = commands::copy::pipeline_copy(sources, dest, args, &excludes, &runner).await;

        if let Err(e) = result {
            return runner.finish_err(e.into());
        }

        runner.finish_ok()
    }
}

pub(crate) async fn handle_move_command(args: &Commands) -> Result<()> {
    handle_move_command_inner(args).await?;
    crate::core::interrupt::check()?;
    Ok(())
}

async fn handle_move_command_inner(args: &Commands) -> Result<()> {
    let cm = args
        .copy_move_args()
        .ok_or_else(|| anyhow::anyhow!("move requires copy/move args"))?;

    reject_dash_sentinel(cm)?;

    if cm.to.is_empty() {
        if cm.paths.len() < 2 {
            bail!(BcmrError::InvalidInput(
                "missing destination — pass at least <SRC> <DEST> or use --to <DEST>".into()
            ));
        }
        validate_named_move_sources(&cm.paths[..cm.paths.len() - 1])?;
        return handle_move_one(args).await;
    }

    validate_named_move_sources(&cm.paths)?;
    let excludes = args.compile_excludes()?;
    let sources = select_transfer_sources(&cm.paths, &excludes);
    if sources.is_empty() {
        return Ok(());
    }
    for dest in &cm.to {
        check_source_collisions(&sources, dest, args)?;
    }
    let mut cleanup = if args.is_dry_run() {
        None
    } else {
        Some(crate::app::move_cleanup::MoveCleanupPlan::capture(&sources, &excludes).await?)
    };

    let mut failures = 0usize;
    for (index, dest) in cm.to.iter().enumerate() {
        if !is_json_mode() && !args.is_quiet() && !crate::ui::operation::live() {
            eprintln!("→ moving to {}", terminal_path(dest));
        }
        crate::ui::operation::start_target(index);
        let result = handle_copy_one(args, Some(dest), cleanup.as_mut()).await;
        if is_json_mode() {
            crate::ui::json::emit_target(index, dest, result.as_ref().err())?;
        }
        if let Err(e) = result {
            crate::core::interrupt::check()?;
            failures += 1;
            if !is_json_mode() {
                eprintln!(
                    "Error moving to {}: {}",
                    terminal_path(dest),
                    terminal_text(&e.to_string())
                );
            }
        }
    }
    if failures > 0 {
        bail!(
            "{} of {} fan-out targets failed; sources preserved",
            failures,
            cm.to.len()
        );
    }

    if args.is_dry_run() {
        if is_json_mode() {
            for src in sources {
                crate::ui::json::emit_path_plan("remove_source", &src, None, "path", None)?;
            }
        }
        return Ok(());
    }

    if let Some(cleanup) = cleanup {
        cleanup.remove().await?;
    }
    Ok(())
}

fn validate_named_move_sources(sources: &[std::path::PathBuf]) -> Result<()> {
    for source in sources {
        let spelling = source.to_string_lossy();
        let remote = crate::core::remote::parse_remote_path(&spelling);
        let path = remote
            .as_ref()
            .map_or(spelling.as_ref(), |remote| remote.path.as_str());
        let separator = |character| {
            if remote.is_some() {
                character == '/'
            } else {
                std::path::is_separator(character)
            }
        };
        // Path::components normalizes a trailing '.', so inspect the spelling.
        let last = path
            .trim_end_matches(separator)
            .rsplit(separator)
            .next()
            .unwrap_or_default();
        #[cfg(windows)]
        let last = if remote.is_none() && last.len() >= 2 && last.as_bytes()[1] == b':' {
            &last[2..]
        } else {
            last
        };
        let unnamed_root = remote.is_none()
            && source.components().all(|component| {
                matches!(
                    component,
                    std::path::Component::RootDir | std::path::Component::Prefix(_)
                )
            });
        if last.is_empty()
            || matches!(last, "." | "..")
            || unnamed_root
            || remote.as_ref().is_some_and(|r| r.is_home_shorthand())
        {
            bail!(
                "move requires a named source, not '{}'; no paths were moved",
                source.display()
            );
        }
    }
    Ok(())
}

async fn handle_move_one(args: &Commands) -> Result<()> {
    use crate::core::remote::parse_remote_path;

    let excludes = args.compile_excludes()?;
    let (sources, dest) = args.get_sources_and_dest().map_err(anyhow::Error::msg)?;

    let selected_sources = select_transfer_sources(sources, &excludes);
    let sources = selected_sources.as_slice();
    if sources.is_empty() {
        return Ok(());
    }
    check_source_collisions(sources, dest, args)?;

    for src in sources {
        validate_source_kind(src, true)?;
    }

    let dest_str = dest.to_string_lossy();
    let remote_dest = parse_remote_path(&dest_str);
    let any_remote_source = sources
        .iter()
        .any(|s| parse_remote_path(&s.to_string_lossy()).is_some());

    if remote_dest.is_some() || any_remote_source {
        return handle_remote_move(args, sources, dest, &excludes).await;
    }

    crate::ui::operation::set_backend("local");
    crate::ui::operation::observe_local_pair(sources, dest);
    if sources.len() > 1 && !crate::core::destination::local_is_directory(dest)? {
        bail!(
            "When moving multiple sources, destination '{}' must be an existing directory or end with a directory separator",
            dest.display()
        );
    }

    let first_display = first_display_name(sources);
    let early = if !args.is_dry_run() {
        start_scanning_runner(args, "Moving", first_display.as_deref())?
    } else {
        None
    };

    let bail_early = |early: Option<ProgressRunner>, e: anyhow::Error| -> Result<()> {
        if let Some(r) = early {
            r.finish_with_error(&e.to_string());
        }
        Err(e)
    };

    let (total_size, source_sizes, approval) = if args.is_force() {
        let plan = match commands::copy::plan_copy(
            sources,
            dest,
            args.is_recursive(),
            true,
            &excludes,
            None,
        )
        .await
        {
            Ok(v) => v,
            Err(e) => return bail_early(early, e.into()),
        };

        let approval = (args.should_prompt_for_overwrite() && !args.is_dry_run())
            .then(|| plan.confirm_overwrites())
            .transpose()?;
        (plan.total_size, plan.source_sizes, approval)
    } else {
        match commands::r#move::source_sizes(
            sources,
            args.is_recursive(),
            &excludes,
            early.as_ref().map(ProgressRunner::handle),
        )
        .await
        {
            Ok((total, sizes)) => (total, sizes, None),
            Err(e) => return bail_early(early, e.into()),
        }
    };

    if args.is_dry_run() {
        if !is_json_mode() {
            println!("DRY RUN MODE: No changes will be made.\n");
        }

        for (src, &source_size) in sources.iter().zip(&source_sizes) {
            commands::r#move::move_path(
                src,
                dest,
                args,
                &excludes,
                &crate::ui::runner::ProgressHandle::silent(),
                None,
                source_size,
            )
            .await?;
        }

        if !is_json_mode() {
            println!(
                "\nSummary: {} source{}, {}",
                sources.len(),
                if sources.len() == 1 { "" } else { "s" },
                format_bytes(total_size as f64)
            );
        }
        return Ok(());
    }

    let runner = resume_or_new_runner(
        early,
        args,
        "Moving",
        first_display.as_deref(),
        total_size,
        args.is_quiet(),
    )?;

    // A native rename does not read the payload for a BLAKE3 comparison.
    // A cross-device or merged move actually copied and verified its files.
    use commands::r#move::MoveOutcome;
    let mut renamed = false;
    let mut copied = false;
    runner.set_verify_mode(false);
    runner.set_total_items(sources.len());
    for (src, source_size) in sources.iter().zip(source_sizes) {
        crate::core::interrupt::check()?;
        match commands::r#move::move_path(
            src,
            dest,
            args,
            &excludes,
            &runner,
            approval.as_ref(),
            source_size,
        )
        .await
        {
            Ok(MoveOutcome::Renamed) => renamed = true,
            Ok(MoveOutcome::CopiedFiles) => copied = true,
            Ok(MoveOutcome::NoFilePayload) => {}
            Err(e) => {
                runner.finish_with_error(&e.to_string());
                return Err(
                    anyhow::Error::new(e).context(format!("Error moving '{}'", src.display()))
                );
            }
        }
        runner.inc_items_processed();
    }
    runner.set_verify_mode(args.is_verify() && copied && !renamed);

    runner.finish_ok()
}

async fn handle_remote_move(
    args: &Commands,
    sources: &[std::path::PathBuf],
    dest: &std::path::Path,
    excludes: &[regex::Regex],
) -> Result<()> {
    use crate::ui::display::{print_dry_run, ActionType};

    let cleanup = if args.is_dry_run() {
        None
    } else {
        Some(crate::app::move_cleanup::MoveCleanupPlan::capture(sources, excludes).await?)
    };
    handle_remote_copy(args, sources, dest, excludes, cleanup.as_ref()).await?;

    if args.is_dry_run() {
        for src in sources {
            let label = src.to_string_lossy();
            if is_json_mode() {
                crate::ui::json::emit_path_plan("remove_source", src, None, "path", None)?;
            } else {
                print_dry_run(ActionType::Remove, &format!("source {}", label), None)?;
            }
        }
        return Ok(());
    }

    if let Some(cleanup) = cleanup {
        cleanup.remove().await?;
    }

    Ok(())
}

pub(crate) async fn handle_remove_command(args: &Commands) -> Result<()> {
    use crate::core::remote::{parse_remote_path, remote_remove, RemotePath};
    use crate::ui::display::{print_dry_run, ActionType};
    use std::path::PathBuf;

    let excludes = args.compile_excludes()?;
    let paths = args.get_remove_paths().map_err(anyhow::Error::msg)?;

    let mut local_paths: Vec<PathBuf> = Vec::new();
    let mut remote_paths: Vec<RemotePath> = Vec::new();
    for p in paths {
        match parse_remote_path(&p.to_string_lossy()) {
            Some(mut r) => {
                r.validate_removal()?;
                r.expand_tilde().await?;
                r.validate_removal()?;
                r.path.truncate(r.path.trim_end_matches('/').len());
                remote_paths.push(r);
            }
            None => local_paths.push(p.clone()),
        }
    }

    if !remote_paths.is_empty() {
        if !excludes.is_empty() {
            anyhow::bail!("--exclude is not supported for remote removal; no paths were removed");
        }
        if args.is_interactive() && !args.is_force() && !args.is_yes() && !args.is_dry_run() {
            anyhow::bail!("--interactive is not supported for remote removal; omit -i for a single confirmation, or use -y/--yes; no paths were removed");
        }
    }

    // Validate the entire local selection before deleting any remote operand.
    // Reuse this plan below, so mixed operations cannot mutate a remote and then
    // discover an invalid or unreadable local path.
    if !local_paths.is_empty() {
        crate::ui::operation::set_backend("local");
    }
    let first_display = first_display_name(&local_paths);
    let early = if args.is_dry_run() || local_paths.is_empty() {
        None
    } else {
        start_scanning_runner(args, "Removing", first_display.as_deref())?
    };
    let files_to_remove =
        commands::remove::check_removes(&local_paths, args.is_recursive(), args, &excludes).await?;

    // Collect both confirmations before mutating either side.
    if !args.is_dry_run()
        && !files_to_remove.is_empty()
        && !args.is_force()
        && !args.is_yes()
        && !args.is_interactive()
        && !confirm_removal(&files_to_remove)?
    {
        if let Some(r) = early {
            r.finish_with_error("cancelled by user");
        }
        return Err(BcmrError::Cancelled.into());
    }

    if !remote_paths.is_empty() {
        crate::ui::operation::plan_remote_removals(remote_paths.len());
        if args.is_dry_run() {
            if !is_json_mode() {
                println!("DRY RUN MODE: No changes will be made.\n");
            }
            for r in &remote_paths {
                print_dry_run(ActionType::Remove, &r.display(), None)?;
            }
        } else {
            if !args.is_force()
                && !args.is_yes()
                && !crate::app::prompts::confirm_remote_removal(&remote_paths)?
            {
                return Err(BcmrError::Cancelled.into());
            }
            let recursive = args.is_recursive();
            let force = args.is_force();
            let dir_only = args.is_dir_only();
            // Discover all transports first. An unreachable second host
            // should not cause the first host to lose its selected files.
            for r in &remote_paths {
                let sftp = crate::core::remote::backend::is_sftp(&r.ssh_target()).await?;
                if sftp && crate::core::remote::backend::automatic() {
                    crate::ui::operation::record_fallback("exec_unavailable");
                }
                crate::ui::operation::set_backend(if sftp { "sftp" } else { "ssh" });
            }
            for r in &remote_paths {
                crate::core::interrupt::check()?;
                remote_remove(r, recursive, force, dir_only).await?;
                crate::ui::operation::complete_remote_removal();
                if args.is_verbose() && !args.is_quiet() && !is_json_mode() {
                    println!("removed {}", terminal_text(&r.display()));
                }
            }
        }

        if local_paths.is_empty() {
            return Ok(());
        }
    }

    if args.is_dry_run() {
        if !is_json_mode() && remote_paths.is_empty() {
            println!("DRY RUN MODE: No changes will be made.\n");
        }

        let total_size: u64 = files_to_remove.iter().map(|f| f.size).sum();
        let file_count = files_to_remove.iter().filter(|f| !f.is_dir).count();
        let dir_count = files_to_remove.iter().filter(|f| f.is_dir).count();

        commands::remove::print_removal_plan(&files_to_remove)?;

        if !is_json_mode() {
            print!(
                "\nSummary: {file_count} file{}",
                if file_count == 1 { "" } else { "s" }
            );
            if dir_count > 0 {
                let noun = if dir_count == 1 {
                    "directory"
                } else {
                    "directories"
                };
                print!(", {dir_count} {noun}");
            }
            println!(", {}", format_bytes(total_size as f64));
        }
        return Ok(());
    }

    let total_size: u64 = files_to_remove.iter().map(|f| f.size).sum();
    let runner = resume_or_new_runner(
        early,
        args,
        "Removing",
        first_display.as_deref(),
        total_size,
        args.is_quiet() || (args.is_interactive() && !args.is_force() && !args.is_yes()),
    )?;

    let result = commands::remove::remove_paths(
        &files_to_remove,
        args,
        !excludes.is_empty(),
        runner.handle(),
    )
    .await;

    match result {
        Ok(()) => runner.finish_ok(),
        Err(e) => {
            runner.finish_with_error(&e.to_string());
            Err(e.into())
        }
    }
}

pub(crate) async fn handle_check_command(args: &Commands) -> Result<output::CheckResult> {
    let excludes = args.compile_excludes()?;
    let (sources, dest) = args.get_sources_and_dest().map_err(anyhow::Error::msg)?;
    use commands::check::Comparison;
    let comparison = match args {
        Commands::Check { no_hash: true, .. } => Comparison::Metadata,
        Commands::Check { checksum: true, .. } => Comparison::Checksum,
        _ => Comparison::Auto,
    };
    commands::check::run(sources, dest, args.is_recursive(), &excludes, comparison).await
}

pub(crate) fn handle_init_command(args: &Commands) -> Result<()> {
    match args {
        Commands::Init {
            shell,
            cmd,
            prefix,
            suffix,
            path,
            no_cmd,
        } => {
            let script = commands::init::generate_init_script(
                shell,
                cmd.as_deref().unwrap_or(""),
                prefix.as_deref(),
                suffix.as_deref(),
                path.as_ref(),
                *no_cmd,
            );
            print!("{}", script);
            Ok(())
        }
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::validate_named_move_sources;
    use std::path::PathBuf;

    #[test]
    fn move_source_validation_rejects_unnamed_operands_without_filesystem_access() {
        for path in [
            "/",
            "////",
            ".",
            "..",
            "tree/.",
            "tree/.///",
            "tree/../",
            "host:/",
            "host:~",
            "host:~user///",
            "host:tree/.",
            "host:tree/../",
        ] {
            let sources = [PathBuf::from("earlier-named-source"), PathBuf::from(path)];
            assert!(validate_named_move_sources(&sources).is_err(), "{path}");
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
            assert!(
                validate_named_move_sources(&[PathBuf::from(path)]).is_err(),
                "{path}"
            );
        }
    }

    #[test]
    fn move_source_validation_allows_named_entries() {
        for path in [
            "../named",
            "./named/",
            "tree/../named",
            "/tmp/named/",
            ".hidden",
            "host:~/named",
            "host:~user/named",
            "host:../named",
            "host:/tmp/named/",
        ] {
            assert!(
                validate_named_move_sources(&[PathBuf::from(path)]).is_ok(),
                "{path}"
            );
        }
        #[cfg(not(windows))]
        for path in ["C:", "C:.", "C:.."] {
            assert!(
                validate_named_move_sources(&[PathBuf::from(path)]).is_ok(),
                "{path}"
            );
        }
    }
}
