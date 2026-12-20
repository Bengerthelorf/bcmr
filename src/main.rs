mod app;
mod cli;
mod commands;
mod config;
mod core;
mod output;
mod ui;

use crate::app::commands::{
    handle_check_command, handle_copy_command, handle_init_command, handle_move_command,
    handle_remove_command,
};
use crate::app::completions::{
    build_completion_command, remote_completion_script, POWERSHELL_REMOTE_INJECT,
};
use crate::app::status::handle_status_command;
use crate::app::updates::background_update_check;
use crate::config::{is_json_mode, set_json_mode};
use anyhow::Result;
use cli::Commands;
use std::io::IsTerminal;
use std::sync::mpsc;

fn maybe_detach(cli: &cli::Cli) -> Result<bool> {
    if cli._bg.is_some() {
        return Ok(false);
    }

    if !cli.background {
        return Ok(false);
    }
    let operation = match cli.command {
        Commands::Copy { .. } => "copy",
        Commands::Move { .. } => "move",
        Commands::Remove { .. } => "remove",
        _ => anyhow::bail!(crate::core::error::BcmrError::InvalidInput(
            "--background is only valid with copy, move, or remove".into()
        )),
    };
    validate_noninteractive_confirmation(cli)?;

    use std::io::Write;
    use std::process::{Command, Stdio};

    let exe = std::env::current_exe()?;
    let job_id = commands::jobs::new_job_id();
    let (log_path, mut log) = commands::jobs::create_log(&job_id)?;

    // The worker inherits the open log. Gate execution on the header write so a
    // fast child cannot overtake it or start destructive work without a log.
    let mut command = Command::new(exe);
    command
        .arg("--_bg")
        .arg(&job_id)
        .args(std::env::args_os().skip(1))
        .stdin(Stdio::piped())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn()?;
    let job_info = commands::jobs::JobInfo {
        r#type: "submitted",
        command: operation,
        schema_version: ui::json::SCHEMA_VERSION,
        job_id,
        pid: child.id(),
        log: log_path.to_string_lossy().into_owned(),
    };
    let header = ui::json::encode_line(&job_info)?;
    writeln!(log, "{header}")?;
    log.flush()?;
    child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("cannot start background job"))?
        .write_all(b"1")?;

    if cli.json {
        writeln!(std::io::stdout().lock(), "{header}")?;
    } else {
        println!(
            "Started background job {} (pid {}). Follow with `bcmr status {} --watch`.",
            job_info.job_id, job_info.pid, job_info.job_id
        );
    }

    let _ = commands::jobs::cleanup_old_jobs(commands::jobs::DEFAULT_GC_RETENTION_SECS);

    Ok(true)
}

fn validate_noninteractive_confirmation(cli: &cli::Cli) -> Result<()> {
    if cli.command.is_dry_run() {
        return Ok(());
    }
    match &cli.command {
        Commands::Copy { args, .. } | Commands::Move { args, .. } if args.force && !args.yes => {
            anyhow::bail!("non-interactive overwrite requires -y/--yes in addition to -f/--force");
        }
        Commands::Remove {
            force,
            yes,
            interactive,
            dry_run,
            ..
        } => {
            if *interactive && !*force && !*yes {
                anyhow::bail!("--interactive cannot be used with JSON or background execution");
            }
            if !*dry_run && !*force && !*yes {
                anyhow::bail!("non-interactive removal requires -y/--yes or -f/--force");
            }
        }
        _ => {}
    }
    Ok(())
}

const NO_ARGS_HINT: &str = "\
Better Copy Move Remove (BCMR) — modern cp/mv/scp/rm with progress, resume, and remote support.

Common usage:
  bcmr copy -r src/ host:dst/        # SSH copy, recursive, with progress
  bcmr copy -V file host:dst/        # full BLAKE3 verify
  bcmr move -r old/ archive/
  bcmr check -r src/ host:dst/       # compare without copying

  bcmr deploy <host>                 # install bcmr remotely for fast-path
  eval \"$(bcmr init zsh --cmd b)\"    # activate bcp/bmv/brm + completions
  bcmr completions zsh --install     # install a completion file (see --help)
  bcmr doctor                        # diagnose ssh / config / PATH issues

Type `bcmr help <command>` or `bcmr <command> --help` for full options.
Configuration: legacy ~/.config/bcmr/config.{toml,yaml} + platform config directory.
Run `bcmr doctor` to inspect configuration layers.
";

fn main() -> std::process::ExitCode {
    if std::env::args_os().len() == 1 {
        print!("{}", NO_ARGS_HINT);
        return std::process::ExitCode::SUCCESS;
    }
    let cli = cli::parse_args();
    if let Some(ref path) = cli.config {
        std::env::set_var("BCMR_CONFIG", path);
    }
    let stdio_server = matches!(cli.command, Commands::Serve { listen: None, .. });
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => return finish(Err(error.into())),
    };
    let result = runtime.block_on(run(cli));
    if stdio_server && result.as_ref().is_err_and(interrupted_error) {
        runtime.shutdown_timeout(std::time::Duration::from_millis(750));
    }
    finish(result)
}

fn finish(result: Result<()>) -> std::process::ExitCode {
    let reported = match ui::operation::finish_operation(result.as_ref().err()) {
        Ok(reported) => reported,
        Err(write_error) => {
            eprintln!("bcmr: failed to emit command result: {write_error}");
            if let Err(error) = &result {
                eprintln!("Error: {}", ui::utils::terminal_text(&format!("{error:#}")));
            }
            return std::process::ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) if is_json_mode() => {
            if !config::json_terminal_emitted() {
                if let Err(write_error) = ui::json::emit_terminal_error(
                    "bcmr",
                    &format!("{error:#}"),
                    &output::error_kind_from(&error),
                ) {
                    eprintln!("bcmr: failed to emit JSON error: {write_error}");
                }
            }
            std::process::ExitCode::from(if interrupted_error(&error) {
                core::interrupt::exit_code()
            } else {
                2
            })
        }
        Err(error) => {
            if !reported {
                eprintln!("Error: {}", ui::utils::terminal_text(&format!("{error:#}")));
            }
            if interrupted_error(&error) {
                std::process::ExitCode::from(core::interrupt::exit_code())
            } else {
                std::process::ExitCode::FAILURE
            }
        }
    }
}

fn interrupted_error(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<core::error::BcmrError>(),
        Some(core::error::BcmrError::Io(error)) if error.kind() == std::io::ErrorKind::Interrupted
    )
}

async fn run(mut cli: cli::Cli) -> Result<()> {
    if cli._bg.is_some() {
        use std::io::Read;
        let mut start = [0u8];
        if !cli.background || std::io::stdin().read_exact(&mut start).is_err() || start != *b"1" {
            anyhow::bail!("background job submission was not completed");
        }
    }
    core::ssh_options::configure(core::ssh_options::SshOptions {
        port: cli.ssh_port,
        identities: cli.ssh_identity.clone(),
        config: cli.ssh_config.clone(),
        jump: cli.ssh_jump.clone(),
    });

    core::remote::backend::configure(&cli.remote_backend);
    core::bandwidth::configure(
        cli.command
            .copy_move_args()
            .and_then(|args| args.bandwidth_limit),
    );
    set_json_mode(cli.json || cli._bg.is_some());
    core::ssh_options::set_batch_only(
        is_json_mode() || cli.background || matches!(cli.command, Commands::CompleteRemote { .. }),
    );
    if is_json_mode()
        && matches!(
            cli.command,
            Commands::Serve { .. }
                | Commands::Init { .. }
                | Commands::CompleteRemote { .. }
                | Commands::Completions { .. }
        )
    {
        anyhow::bail!(crate::core::error::BcmrError::InvalidInput(
            "--json cannot be combined with shell code, completion or protocol output".into()
        ));
    }
    if !cli.background || cli._bg.is_some() {
        ui::operation::begin_operation(&cli.command);
    }

    let _interrupt_guard = if matches!(
        cli.command,
        Commands::Copy { .. }
            | Commands::Move { .. }
            | Commands::Remove { .. }
            | Commands::Status { watch: true, .. }
            | Commands::Serve { .. }
    ) {
        Some(core::interrupt::install().await?)
    } else {
        None
    };
    core::interrupt::check()?;

    validate_explicit_endpoints(&cli.command)?;
    expand_path_bookmarks(&mut cli.command)?;
    validate_explicit_endpoints(&cli.command)?;

    app::commands::validate_transfer_modes(&cli.command)?;
    if maybe_detach(&cli)? {
        return Ok(());
    }

    if is_json_mode() {
        validate_noninteractive_confirmation(&cli)?;
    }
    app::source_patterns::expand_copy_move_sources(&mut cli.command).await?;
    core::interrupt::check()?;

    let update_rx = background_update_check(&cli.command);

    match &cli.command {
        Commands::Copy { .. } => {
            handle_copy_command(&cli.command).await?;
            core::interrupt::check()?;
        }
        Commands::Move { .. } => handle_move_command(&cli.command).await?,
        Commands::Remove { .. } => {
            handle_remove_command(&cli.command).await?;
            core::interrupt::check()?;
        }
        Commands::Check { .. } => {
            let result = handle_check_command(&cli.command).await;
            match result {
                Ok(r) => {
                    if is_json_mode() {
                        let out = output::CommandOutput::Check(r);
                        ui::json::write_line(&out)?;
                        let code = out.exit_code();
                        if code != 0 {
                            std::process::exit(code);
                        }
                    } else {
                        let in_sync = r.in_sync;
                        output::print_check_human(&r);
                        if !in_sync {
                            std::process::exit(1);
                        }
                    }
                }
                Err(e) => {
                    if is_json_mode() {
                        let out = output::error_output("check", &e);
                        ui::json::write_line(&out)?;
                        std::process::exit(2);
                    } else {
                        return Err(e);
                    }
                }
            }
        }
        Commands::Status {
            job_id,
            rm,
            all,
            gc,
            watch,
            ..
        } => {
            if *watch {
                let id = job_id
                    .as_deref()
                    .expect("clap requires job_id with --watch");
                let mode = commands::remote_copy::progress_mode(&cli.command);
                app::status::watch_job(id, mode).await?;
            } else {
                handle_status_command(job_id, *rm, *all, *gc)?;
            }
        }
        Commands::Init { .. } => handle_init_command(&cli.command)?,
        Commands::Update { check } => {
            let check = *check;
            tokio::task::spawn_blocking(move || commands::update::run(check)).await??;
        }
        Commands::Serve { root, listen } => {
            if let Some(addr) = listen {
                let parsed: std::net::SocketAddr = addr.parse().map_err(|e| {
                    anyhow::anyhow!("bcmr serve --listen: invalid address '{addr}': {e}")
                })?;
                commands::serve::run_listen(root.clone(), parsed).await?;
            } else {
                commands::serve::run(root.clone()).await?;
            }
        }
        Commands::Deploy {
            targets,
            path,
            sudo,
        } => {
            let remote_path = path.as_deref().unwrap_or("~/.local/bin/bcmr");
            commands::deploy::run(targets, remote_path, *sudo).await?;
        }
        Commands::Doctor { hosts } => {
            commands::doctor::run(hosts, is_json_mode()).await?;
        }
        Commands::Ls { path } => commands::inspect::ls(path).await?,
        Commands::Stat { path } => commands::inspect::stat(path).await?,
        Commands::Du { path } => commands::inspect::du(path).await?,
        Commands::Hash { path } => commands::inspect::hash(path).await?,
        Commands::CompleteRemote { partial } => {
            for entry in crate::core::remote::complete_remote_path(partial).await? {
                println!("{}", entry);
            }
        }
        Commands::Completions {
            shell,
            install,
            print,
            uninstall,
        } => {
            let mut cmd = tokio::task::spawn_blocking(build_completion_command).await?;
            let mut buf = Vec::new();
            clap_complete::generate(*shell, &mut cmd, "bcmr", &mut buf);
            let base = String::from_utf8(buf).expect("clap generated invalid UTF-8");

            let script = if *shell == clap_complete::Shell::PowerShell {
                base.replacen(
                    "param($wordToComplete, $commandAst, $cursorPosition)\n",
                    &format!(
                        "param($wordToComplete, $commandAst, $cursorPosition)\n{}\n",
                        POWERSHELL_REMOTE_INJECT
                    ),
                    1,
                )
            } else {
                format!("{}{}", base, remote_completion_script(shell))
            };

            if *install {
                commands::completions::run_install(*shell, &script, *print, *uninstall)?;
            } else {
                print!("{}", script);
            }
        }
    }

    if !is_json_mode() {
        show_update_hint(update_rx);
    }

    Ok(())
}

fn validate_explicit_endpoints(command: &Commands) -> Result<()> {
    let validate = |path: &std::path::Path| -> Result<()> {
        core::remote::validate_explicit_remote_path(&path.to_string_lossy())?;
        Ok(())
    };
    match command {
        Commands::Copy { args, .. } | Commands::Move { args, .. } => {
            for path in args.paths.iter().chain(args.to.iter()) {
                validate(path)?;
            }
        }
        Commands::Check { paths, .. } | Commands::Remove { paths, .. } => {
            for path in paths {
                validate(path)?;
            }
        }
        Commands::Ls { path }
        | Commands::Stat { path }
        | Commands::Du { path }
        | Commands::Hash { path } => validate(path)?,
        Commands::CompleteRemote { partial } => {
            core::remote::validate_explicit_remote_path(partial)?
        }
        _ => {}
    }
    Ok(())
}

fn expand_path_bookmarks(cmd: &mut Commands) -> Result<()> {
    match cmd {
        Commands::Copy { args, .. } | Commands::Move { args, .. } => {
            for p in args.paths.iter_mut().chain(args.to.iter_mut()) {
                resolve_bookmark(p)?;
            }
        }
        Commands::Check { paths, .. } | Commands::Remove { paths, .. } => {
            for p in paths.iter_mut() {
                resolve_bookmark(p)?;
            }
        }
        Commands::Ls { path }
        | Commands::Stat { path }
        | Commands::Du { path }
        | Commands::Hash { path } => resolve_bookmark(path)?,
        _ => {}
    }
    Ok(())
}

fn resolve_bookmark(p: &mut std::path::PathBuf) -> Result<()> {
    let s = p.to_string_lossy();
    let Some((name, _suffix)) = config::parse_alias_token(&s) else {
        return Ok(());
    };
    if !config::is_valid_alias_name(name) {
        anyhow::bail!(
            "invalid alias name '@{name}'; alias names must match [A-Za-z_][A-Za-z0-9_-]*. \
             To refer to a literal file whose name starts with '@', use './{}'",
            s
        );
    }
    let table = &config::CONFIG.paths;
    match config::resolve_path_alias(&s, table) {
        Some(resolved) => {
            *p = std::path::PathBuf::from(resolved);
            Ok(())
        }
        None => {
            let suggestion = nearest_alias(name, table.keys());
            let mut msg = format!("unknown path alias '@{name}'");
            if let Some(near) = suggestion {
                msg.push_str(&format!(" — did you mean '@{near}'?"));
            }
            if table.is_empty() {
                msg.push_str(
                    "\nNo aliases configured. Add a [paths] table to ~/.config/bcmr/config.toml.",
                );
            } else {
                let mut sorted: Vec<&str> = table.keys().map(String::as_str).collect();
                sorted.sort_unstable();
                msg.push_str(&format!("\nKnown aliases: {}", sorted.join(", ")));
            }
            msg.push_str(&format!(
                "\nTo refer to a literal file named '@{name}', use './{}'",
                s
            ));
            anyhow::bail!("{msg}");
        }
    }
}

fn nearest_alias<'a>(
    target: &str,
    candidates: impl Iterator<Item = &'a String>,
) -> Option<&'a str> {
    candidates
        .map(|c| (levenshtein(target, c), c.as_str()))
        .filter(|(d, c)| *d <= (c.len() / 2 + 1).max(2))
        .min_by_key(|(d, _)| *d)
        .map(|(_, c)| c)
}

fn levenshtein(a: &str, b: &str) -> usize {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ac) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &bc) in b.iter().enumerate() {
            let cost = if ac == bc { 0 } else { 1 };
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

fn show_update_hint(update_rx: Option<mpsc::Receiver<Option<String>>>) {
    if let Some(rx) = update_rx {
        if let Ok(Some(version)) = rx.try_recv() {
            let message = format!(
                "↑ Update available: v{} → v{} (run `{}`)",
                env!("CARGO_PKG_VERSION"),
                version,
                app::installation::update_command()
            );
            if crate::ui::progress::color_disabled_by_env()
                || crate::ui::progress::terminal_controls_disabled_by_env()
                || !std::io::stderr().is_terminal()
            {
                eprintln!("{message}");
            } else {
                eprintln!("\x1b[33m{message}\x1b[0m");
            }
        }
    }
}

#[cfg(test)]
mod future_stack_tests {
    #[test]
    fn command_dispatch_future_stays_within_stack_budget() {
        fn future_size<Future>(_: impl FnOnce(super::cli::Cli) -> Future) -> usize {
            std::mem::size_of::<Future>()
        }
        let bytes = future_size(super::run);
        assert!(
            bytes <= 128 * 1024,
            "command dispatch future occupies {bytes} bytes"
        );
    }
}
