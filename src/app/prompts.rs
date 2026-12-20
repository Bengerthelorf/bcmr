use crate::commands;
use crate::config::is_json_mode;
use crate::core::error::BcmrError;
use crate::ui::utils::{format_bytes, terminal_path, terminal_text};
use anyhow::Result;
use std::io::{self, IsTerminal, Write};

/// A terminal read can otherwise outlive SIGINT/SIGTERM. A plain reader thread
/// lets the CLI exit on cancellation without waiting for an answer at shutdown.
fn read_answer() -> Result<String, BcmrError> {
    use crate::core::interrupt;
    use std::sync::mpsc::{self, RecvTimeoutError};

    interrupt::check()?;
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("bcmr-confirm".into())
        .spawn(move || {
            let mut line = String::new();
            let result = io::stdin().read_line(&mut line).map(|_| line);
            let _ = tx.send(result);
        })?;
    loop {
        interrupt::check()?;
        match rx.recv_timeout(std::time::Duration::from_millis(50)) {
            Ok(answer) => {
                interrupt::check()?;
                let line = answer?;
                if !line.ends_with('\n') {
                    return Err(BcmrError::Cancelled);
                }
                return Ok(line);
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("confirmation reader stopped").into());
            }
        }
    }
}

pub(crate) fn read_consent(allow_word: bool) -> Result<bool, BcmrError> {
    let line = read_answer().inspect_err(|_| {
        let _ = writeln!(io::stdout().lock());
    })?;
    if !io::stdout().is_terminal() {
        writeln!(io::stdout().lock())?;
    }
    let answer = line.trim();
    Ok(answer.eq_ignore_ascii_case("y") || (allow_word && answer.eq_ignore_ascii_case("yes")))
}

pub(crate) fn prompt_yes_no(message: &str) -> Result<bool> {
    if is_json_mode() {
        anyhow::bail!("confirmation required in JSON mode — pass -y/--yes explicitly");
    }
    if !std::io::stdin().is_terminal() {
        anyhow::bail!(
            "confirmation required but stdin is not a terminal — pass -y to skip the prompt"
        );
    }
    print!("{} [y/N] ", message);
    io::stdout().flush()?;
    Ok(read_consent(false)?)
}

pub(crate) fn confirm_overwrite(files: &[commands::copy::FileToOverwrite]) -> Result<bool> {
    if is_json_mode() {
        anyhow::bail!("overwrite confirmation required in JSON mode — pass -y/--yes explicitly");
    }
    println!("\nThe following items will be overwritten:");
    for file in files {
        println!(
            "  {} {}",
            if file.is_dir { "DIR:" } else { "FILE:" },
            terminal_path(&file.path)
        );
    }
    prompt_yes_no("\nDo you want to proceed?")
}

pub(crate) fn confirm_removal(files: &[commands::remove::FileToRemove]) -> Result<bool> {
    if is_json_mode() {
        anyhow::bail!("removal confirmation required in JSON mode — pass -y/--yes explicitly");
    }
    let mut total_size = 0u64;
    let mut file_count = 0;
    let mut dir_count = 0;

    for file in files {
        if file.is_dir {
            dir_count += 1;
        } else {
            file_count += 1;
            total_size = total_size
                .checked_add(file.size)
                .ok_or_else(|| anyhow::anyhow!("removal size overflow"))?;
        }
    }

    println!("\nThe following items will be removed:");
    println!("  Files: {}", file_count);
    println!("  Directories: {}", dir_count);
    if total_size > 0 {
        println!("  Total size: {}", format_bytes(total_size as f64));
    }

    for file in files {
        println!(
            "  {} {}{}",
            if file.is_dir { "DIR:" } else { "FILE:" },
            terminal_path(&file.path),
            if !file.is_dir && file.size > 0 {
                format!(" ({})", format_bytes(file.size as f64))
            } else {
                String::new()
            }
        );
    }

    prompt_yes_no("\nDo you want to proceed?")
}

pub(crate) fn confirm_remote_removal(paths: &[crate::core::remote::RemotePath]) -> Result<bool> {
    if is_json_mode() {
        anyhow::bail!("removal confirmation required in JSON mode — pass -y/--yes explicitly");
    }
    println!("\nThe following remote paths will be removed:");
    for r in paths {
        println!("  REMOTE: {}", terminal_text(&r.display()));
    }
    prompt_yes_no("\nDo you want to proceed?")
}

pub(crate) fn first_display_name(paths: &[std::path::PathBuf]) -> Option<String> {
    paths.first().map(|p| {
        p.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    })
}

#[cfg(test)]
mod tests {
    use super::prompt_yes_no;

    #[test]
    fn json_output_never_implies_destructive_confirmation() {
        crate::config::set_json_mode(true);
        let result = prompt_yes_no("delete?");
        crate::config::set_json_mode(false);

        assert!(
            result.is_err(),
            "JSON is an output format and must never behave like --yes"
        );
    }
}
