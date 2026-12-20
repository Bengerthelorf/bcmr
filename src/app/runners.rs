use crate::cli::Commands;
use crate::commands::remote_copy::progress_mode;
use crate::config::is_json_mode;
use crate::ui::runner::ProgressRunner;
use anyhow::Result;

pub(crate) fn start_scanning_runner(
    args: &Commands,
    operation: &str,
    first_display: Option<&str>,
) -> Result<Option<ProgressRunner>> {
    let prompting = args.should_prompt_for_overwrite()
        || (matches!(args, Commands::Remove { .. }) && !args.is_force() && !args.is_yes());
    if !is_json_mode() && (!crate::ui::operation::live() || prompting) {
        return Ok(None);
    }
    let runner = ProgressRunner::new(
        0,
        progress_mode(args),
        args.is_quiet(),
        is_json_mode(),
        crate::core::cleanup::cleanup_partial_files,
    )?;
    runner.set_operation_type(operation);
    runner.set_scanning(true);
    if let Some(name) = first_display {
        runner.set_current_file(name, 0);
    }
    Ok(Some(runner))
}

pub(crate) fn resume_or_new_runner(
    early: Option<ProgressRunner>,
    args: &Commands,
    operation: &str,
    first_display: Option<&str>,
    total_size: u64,
    silent: bool,
) -> Result<ProgressRunner> {
    if let Some(r) = early {
        r.set_total_bytes(total_size);
        r.set_scanning(false);
        r.set_verify_mode(args.is_verify());
        if let Some(name) = first_display {
            r.set_current_file(name, 0);
        }
        return Ok(r);
    }
    let r = ProgressRunner::new(
        total_size,
        progress_mode(args),
        silent,
        is_json_mode(),
        crate::core::cleanup::cleanup_partial_files,
    )?;
    r.set_operation_type(operation);
    r.set_verify_mode(args.is_verify());
    if let Some(name) = first_display {
        r.set_current_file(name, 0);
    }
    Ok(r)
}
