use crate::cli::ProgressMode;
use crate::commands;
use crate::config::is_json_mode;
use crate::ui::inline::Watch;
use crate::ui::json::SCHEMA_VERSION;
use crate::ui::progress::{renderer_kind, RendererKind};
use crate::ui::utils::{format_bytes, terminal_text};
use anyhow::{anyhow, Result};
use serde::Deserialize;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(200);
const STARTUP_GRACE: Duration = Duration::from_secs(1);

pub(crate) fn status_detail(latest: &str) -> String {
    serde_json::from_str::<serde_json::Value>(latest)
        .ok()
        .and_then(|v| {
            let ty = v.get("type")?.as_str()?;
            match ty {
                "progress" if v["phase"] == "finalizing" => Some("finalizing".into()),
                "progress" => v
                    .get("percent")
                    .and_then(|p| p.as_f64())
                    .map(|p| format!("{:.1}%", p)),
                "result" => match v.get("status").and_then(|s| s.as_str()) {
                    Some("success") if v["dry_run"] == true => Some("preview complete".into()),
                    Some("success") if v["verified"] == true => Some("complete, verified".into()),
                    Some("success") => Some("complete".to_string()),
                    Some(_) => v
                        .get("error")
                        .and_then(|e| e.as_str())
                        .map(|text| terminal_text(text).into_owned())
                        .or_else(|| Some("error".to_string())),
                    None => None,
                },
                _ => None,
            }
        })
        .unwrap_or_default()
}

pub(crate) fn handle_status_command(
    job_id: &Option<String>,
    rm: bool,
    all: bool,
    gc: bool,
) -> Result<()> {
    if gc {
        let removed = commands::jobs::cleanup_old_jobs(commands::jobs::DEFAULT_GC_RETENTION_SECS);
        if is_json_mode() {
            crate::ui::json::write_line(
                &serde_json::json!({"schema_version":SCHEMA_VERSION,"command":"status","action": "gc", "removed": removed}),
            )?;
        } else {
            println!("Removed {} old job log(s).", removed);
        }
        return Ok(());
    }

    if rm {
        if all {
            let removed = commands::jobs::remove_all_jobs();
            if is_json_mode() {
                crate::ui::json::write_line(
                    &serde_json::json!({"schema_version":SCHEMA_VERSION,"command":"status","action": "rm", "scope": "all", "removed": removed}),
                )?;
            } else {
                println!("Removed {} job log(s).", removed);
            }
            return Ok(());
        }
        let id = job_id.as_deref().ok_or_else(|| {
            anyhow!("--rm needs a job id (or pass --all to remove inactive jobs)")
        })?;
        if !commands::jobs::remove_job(id)? {
            return Err(anyhow!("job '{id}' not found"));
        }
        if is_json_mode() {
            crate::ui::json::write_line(
                &serde_json::json!({"schema_version":SCHEMA_VERSION,"command":"status","action": "rm", "job_id": id, "removed": true}),
            )?;
        } else {
            println!("Removed job '{id}'.");
        }
        return Ok(());
    }

    match job_id {
        Some(id) => {
            let (state, latest) = commands::jobs::job_state(id)?;
            if is_json_mode() {
                let latest_val: serde_json::Value =
                    serde_json::from_str(&latest).unwrap_or(serde_json::Value::Null);
                let wrapper = serde_json::json!({
                    "schema_version": SCHEMA_VERSION, "command": "status",
                    "job_id": id,
                    "state": state.as_str(),
                    "latest": latest_val,
                });
                crate::ui::json::write_line(&wrapper)?;
            } else {
                println!("{}\t{}\t{}", id, state.as_str(), status_detail(&latest));
            }
        }
        None => {
            let jobs = commands::jobs::list_jobs()?;
            if jobs.is_empty() && !is_json_mode() {
                println!("No jobs found.");
            }
            if is_json_mode() {
                let arr: Vec<_> = jobs
                    .iter()
                    .map(|j| {
                        let latest_val: serde_json::Value =
                            serde_json::from_str(&j.latest).unwrap_or(serde_json::Value::Null);
                        serde_json::json!({
                            "schema_version": SCHEMA_VERSION, "command": "status",
                            "job_id": j.id,
                            "state": j.state.as_str(),
                            "latest": latest_val,
                        })
                    })
                    .collect();
                crate::ui::json::write_line(&arr)?;
            } else {
                for j in &jobs {
                    println!(
                        "{}\t{}\t{}",
                        j.id,
                        j.state.as_str(),
                        status_detail(&j.latest)
                    );
                }
            }
        }
    }
    Ok(())
}

pub(crate) async fn watch_job(job_id: &str, mode: ProgressMode) -> Result<()> {
    let output = renderer_kind(mode, false, is_json_mode());
    tokio::select! {
        biased;
        _ = crate::core::interrupt::cancelled() => {
            if output == RendererKind::Json {
                crate::config::mark_json_terminal_emitted();
            }
            Err(crate::core::error::BcmrError::Io(io::Error::new(
                io::ErrorKind::Interrupted,
                "stopped watching; no cancellation sent to the background job",
            )).into())
        }
        result = follow(job_id, output) => result,
    }
}

async fn follow(job_id: &str, output: RendererKind) -> Result<()> {
    let log = commands::jobs::log_path(job_id)?;

    let deadline = Instant::now() + STARTUP_GRACE;
    while !log.exists() && Instant::now() < deadline {
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    if !log.exists() {
        return Err(anyhow!("job '{}' not found", job_id));
    }

    let mut file = commands::jobs::open_log(&log)?;
    let json = output == RendererKind::Json;
    let mut watch = (output == RendererKind::Inline).then(Watch::new);
    let mut offset = 0u64;
    let mut buffer = Vec::new();
    let mut header_pid: Option<u32> = None;
    let mut confirm_dead = false;
    let mut first_failure = None;

    loop {
        let new = read_new_lines(&mut file, offset, &mut buffer)?;
        let more = new.new_offset - offset >= commands::jobs::MAX_EVENT_BYTES as u64;
        offset = new.new_offset;
        for line in new.lines {
            let event: serde_json::Value = serde_json::from_str(&line)
                .map_err(|_| anyhow!("invalid event in job '{job_id}'"))?;
            if header_pid.is_none() {
                header_pid = Some(commands::jobs::validated_pid(&event, job_id)?);
            }
            if json {
                crate::ui::json::write_line(&event)?;
            }
            if event["type"] == "result" {
                if event["status"] == "success" {
                    if !json {
                        Watch::write_success(watch, &event)?;
                    }
                    return Ok(());
                }
                if json {
                    crate::config::mark_json_terminal_emitted();
                } else {
                    let message = failure_detail(&event, first_failure);
                    if output != RendererKind::Plain {
                        return Err(anyhow!("{message}"));
                    }
                    writeln!(io::stdout().lock(), "Error: {}", terminal_text(&message))?;
                }
                return Err(anyhow!("job '{job_id}' failed"));
            }
            if !json
                && first_failure.is_none()
                && event["type"] == "target"
                && event["status"] == "error"
            {
                first_failure = event["error"].as_str().map(str::to_owned);
            }
            if output == RendererKind::Plain {
                print_log_line(&event)?;
            }
            if let Some(live) = &mut watch {
                live.update(event);
            }
        }
        if more {
            tokio::task::yield_now().await;
            continue;
        }
        if let Some(pid) = header_pid {
            if !commands::jobs::is_pid_alive(pid) {
                // The writer may have finished between the read and the PID check.
                if !confirm_dead {
                    confirm_dead = true;
                    continue;
                }
                if json {
                    crate::ui::json::write_line(&serde_json::json!({
                        "schema_version": SCHEMA_VERSION, "command": "status",
                        "type": "watch",
                        "status": "writer_dead",
                        "pid": pid,
                    }))?;
                    crate::config::mark_json_terminal_emitted();
                }
                return Err(anyhow!(
                    "job '{}' writer died without emitting a result event",
                    job_id
                ));
            }
        } else if Instant::now() >= deadline {
            return Err(anyhow!("missing or incomplete header for job '{job_id}'"));
        }
        if let Some(live) = &mut watch {
            live.refresh()?;
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

struct NewLines {
    lines: Vec<String>,
    new_offset: u64,
}

fn read_new_lines(file: &mut File, from: u64, scratch: &mut Vec<u8>) -> Result<NewLines> {
    if file.metadata()?.len() < from {
        return Err(anyhow!("job log was truncated"));
    }
    file.seek(SeekFrom::Start(from))?;
    let mut reader = BufReader::new(file);
    let mut lines = Vec::new();
    let mut consumed = from;
    loop {
        scratch.clear();
        let count = reader
            .by_ref()
            .take(commands::jobs::MAX_EVENT_BYTES as u64 + 1)
            .read_until(b'\n', scratch)?;
        if count > commands::jobs::MAX_EVENT_BYTES {
            return Err(anyhow!("oversized job event"));
        }
        // A writer can be halfway through a UTF-8 character at EOF.
        if !scratch.ends_with(b"\n") {
            break;
        }
        let line = std::str::from_utf8(scratch)?.trim();
        if !line.is_empty() {
            lines.push(line.to_string());
        }
        consumed += count as u64;
        if consumed - from >= commands::jobs::MAX_EVENT_BYTES as u64 {
            break;
        }
    }
    Ok(NewLines {
        lines,
        new_offset: consumed,
    })
}

fn failure_detail(event: &serde_json::Value, first_failure: Option<String>) -> String {
    let reason = event["error"].as_str().unwrap_or("job failed");
    let mut message = reason.strip_prefix("Error ").unwrap_or(reason).to_owned();
    if let Some(reason) = first_failure.filter(|reason| !message.contains(reason)) {
        message.push_str(&format!("; first target error: {reason}"));
    }
    if let Ok(state) = crate::ui::operation::FileState::deserialize(&event["file_state"]) {
        message.push_str(&format!(" (at job exit: {state})"));
    }
    message
}

fn print_log_line(event: &serde_json::Value) -> io::Result<()> {
    let text = |key: &str| event[key].as_str().unwrap_or_default();
    let number = |key: &str| event[key].as_u64().unwrap_or_default();
    let line = match text("type") {
        "progress" => {
            let percent = event["percent"].as_f64().unwrap_or_default();
            let mut line = format!(
                "{percent:>5.1}%  {} / {}  {}/s  {}",
                format_bytes(number("bytes_done") as f64),
                format_bytes(number("bytes_total") as f64),
                format_bytes(number("speed_bps") as f64),
                text("file"),
            );
            if text("phase") == "finalizing" {
                line.push_str(" | finalizing");
            }
            line.push_str(match text("verification") {
                "pending" => " | BLAKE3 pending",
                "verifying" => " | Verifying BLAKE3",
                _ => "",
            });
            line
        }
        "plan" => {
            let mut line = format!("Preview: {} {}", text("action"), text("path"));
            if let Some(destination) = event["destination"].as_str() {
                line.push_str(&format!(" -> {destination}"));
            }
            line
        }
        "target" => {
            let mut line = format!(
                "Target {}/{}: {} | {}",
                number("index").saturating_add(1),
                number("targets_total"),
                text("destination"),
                text("status"),
            );
            if let Some(error) = event["error"].as_str() {
                line.push_str(&format!(" | {error}"));
            }
            line
        }
        _ if event["job_id"].is_string() => {
            format!("Job {} (pid {})", text("job_id"), number("pid"))
        }
        _ => event.to_string(),
    };
    writeln!(io::stdout().lock(), "{}", terminal_text(&line))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_requires_a_valid_pid() {
        for invalid in [0, -1, 4294967297_i64] {
            let header = serde_json::json!({"job_id":"a","pid":invalid});
            assert!(commands::jobs::validated_pid(&header, "a").is_err());
        }
        let header = serde_json::json!({"job_id":"a","pid":4321});
        assert_eq!(commands::jobs::validated_pid(&header, "a").unwrap(), 4321);
    }

    #[test]
    fn incomplete_utf8_event_is_retried() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("partial.jsonl");
        let line = "{\"file\":\"中\"}\n".as_bytes();
        std::fs::write(&path, &line[..line.len() - 4]).unwrap();
        let mut buf = Vec::new();
        let mut file = File::open(&path).unwrap();
        let r = read_new_lines(&mut file, 0, &mut buf).unwrap();
        assert_eq!(r.new_offset, 0);
        assert!(r.lines.is_empty());
        std::fs::write(&path, line).unwrap();
        let r = read_new_lines(&mut file, r.new_offset, &mut buf).unwrap();
        assert_eq!(r.lines, [r#"{"file":"中"}"#]);
    }

    #[test]
    fn read_new_lines_returns_appended_only() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("log.jsonl");
        std::fs::write(&p, "{\"type\":\"progress\"}\n{\"type\":\"result\"}\n").unwrap();
        let mut buf = Vec::new();
        let mut file = File::open(&p).unwrap();
        let r1 = read_new_lines(&mut file, 0, &mut buf).unwrap();
        assert_eq!(r1.lines.len(), 2);
        let r2 = read_new_lines(&mut file, r1.new_offset, &mut buf).unwrap();
        assert!(r2.lines.is_empty());
        std::fs::write(
            &p,
            "{\"type\":\"progress\"}\n{\"type\":\"result\"}\n{\"type\":\"extra\"}\n",
        )
        .unwrap();
        let r3 = read_new_lines(&mut file, r1.new_offset, &mut buf).unwrap();
        assert_eq!(r3.lines.len(), 1);
        assert!(r3.lines[0].contains("extra"));
    }
}
