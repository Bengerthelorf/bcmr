use crate::ui::operation::{record_phase, Operation, OPERATION};
use crate::ui::progress::ProgressRenderer;
use crate::ui::state::ProgressData;
use serde::Serialize;
use serde_json::json;
use std::io::{self, Write};
use std::path::Path;
use std::time::Instant;

pub const SCHEMA_VERSION: u8 = 1;

/// A replacement character is a display hint, never a filesystem key.
pub(crate) fn path_bytes_hex(path: &Path) -> Option<String> {
    if path.to_str().is_some() {
        return None;
    }
    use std::fmt::Write;
    let raw = path.as_os_str().as_encoded_bytes();
    let mut hex = String::with_capacity(raw.len() * 2);
    for byte in raw {
        write!(&mut hex, "{byte:02x}").expect("writing to a string");
    }
    Some(hex)
}

pub fn emit_path_plan(
    action: &str,
    path: &Path,
    dest: Option<&Path>,
    kind: &str,
    size: Option<u64>,
) -> io::Result<()> {
    let mut line = json!({"schema_version": SCHEMA_VERSION, "type": "plan", "action": action, "path": path.to_string_lossy(), "kind": kind});
    if let Some(raw) = path_bytes_hex(path) {
        line["path_bytes_hex"] = raw.into();
    }
    if let Some(dest) = dest {
        line["destination"] = dest.to_string_lossy().into();
        if let Some(raw) = path_bytes_hex(dest) {
            line["destination_bytes_hex"] = raw.into();
        }
    }
    let mut state = OPERATION.lock();
    let Some(op) = state.as_mut() else {
        return Ok(());
    };
    op.planned += 1;
    if let Some(size) = size {
        line["file_size"] = size.into();
        op.planned_bytes = op
            .planned_bytes
            .checked_add(size)
            .ok_or_else(|| io::Error::other("selected plan size exceeds u64"))?;
    }
    line["command"] = op.command.into();
    if let Some(index) = op.target_index {
        line["target_index"] = index.into();
    }
    write_line(&line)
}

pub fn emit_target(
    index: usize,
    dest: &std::path::Path,
    error: Option<&anyhow::Error>,
) -> io::Result<()> {
    let mut state = OPERATION.lock();
    let Some(op) = state.as_mut() else {
        return Ok(());
    };
    let mut line = json!({
        "schema_version": SCHEMA_VERSION, "type":"target", "command":op.command,
        "index":index, "targets_total":op.targets_total, "destination":dest.to_string_lossy(),
        "status": if error.is_some() { "error" } else { "success" },
    });
    op.target_index = None;
    if let Some(raw) = path_bytes_hex(dest) {
        line["destination_bytes_hex"] = raw.into();
    }
    if let Some(backend) = op.target_backend.take() {
        line["backend"] = backend.into();
    }
    if let Some(error) = error {
        let kind = crate::output::error_kind_from(error);
        line["error"] = format!("{error:#}").into();
        line["error_kind"] = kind.clone().into();
        op.first_failure.get_or_insert(kind);
        op.targets_failed += 1;
    }
    write_line(&line)
}

pub(super) fn write_result(op: Operation, error: Option<&anyhow::Error>) -> io::Result<()> {
    let duration = op.started.elapsed().as_secs_f64();
    let bytes = if op.dry_run { 0 } else { op.bytes };
    let transferred = if op.dry_run { 0 } else { op.transferred };
    let mut line = json!({
        "schema_version":SCHEMA_VERSION, "type":"result", "command":op.command,
        "operation":op.label, "status":if error.is_some() { "error" } else { "success" },
        "dry_run":op.dry_run, "bytes_total":bytes, "bytes_done":bytes, "bytes_transferred":transferred,
        "duration_secs":duration, "verification_requested":op.verify_requested,
    });
    if op.dry_run || op.planned_bytes > bytes {
        line["bytes_planned"] = op.planned_bytes.into();
    }
    if op.renamed > 0 {
        line["bytes_renamed"] = op.renamed.into();
    }
    if let Some(state) = error.and_then(|_| op.file_state()) {
        line["file_state"] = json!(state);
    }
    if !op.fallback_reasons.is_empty() {
        line["fallback_reasons"] = op.fallback_reasons.into();
    }
    if let Some(backend) = op.backend {
        line["backend"] = backend.into();
    }
    if let Some(error) = error {
        line["error"] = format!("{error:#}").into();
        // Fan-out failures use the first target's classification for a
        // generic aggregate error. An interrupt ends the command itself,
        // even if a previous destination already reported a separate error.
        let kind = crate::output::error_kind_from(error);
        line["error_kind"] = op
            .first_failure
            .filter(|_| kind != "cancelled")
            .unwrap_or(kind)
            .into();
    } else {
        line["avg_speed_bps"] = if duration > 0.0 {
            (transferred as f64 / duration) as u64
        } else {
            0
        }
        .into();
        if op.verify_requested && op.verified && op.phases > 0 && !op.dry_run {
            line["verified"] = true.into();
        }
    }
    if op.skipped != 0 {
        line["bytes_skipped"] = op.skipped.into();
    }
    if op.directories_prepared != 0 {
        line["directories_prepared"] = op.directories_prepared.into();
    }
    if op.reflinks != 0 {
        line["reflink_count"] = op.reflinks.into();
        line["bytes_reflinked"] = op.reflink_bytes.into();
    }
    if op.dry_run {
        line["items_planned"] = op.planned.into();
    } else if let Some(total) = op.items_total {
        line["items_done"] = op.items_done.into();
        line["items_total"] = total.into();
    }
    if op.remote_operands != 0 {
        line["remote_operands"] = op.remote_operands.into();
        line["bytes_complete"] = false.into();
    }
    if op.targets_total > 0 {
        line["targets_total"] = op.targets_total.into();
        line["targets_failed"] = op.targets_failed.into();
        line["targets_attempted"] = op.targets_attempted.into();
    }
    write_line(&line)
}

pub struct JsonProgress {
    data: ProgressData,
    last_emit: Option<Instant>,
    finished: bool,
    last_snapshot: Option<Snapshot>,
}

#[derive(PartialEq, Eq)]
struct Snapshot {
    current_bytes: u64,
    total_bytes: u64,
    items: usize,
    items_total: Option<usize>,
    scanning: bool,
    active: usize,
    verifying: bool,
    verify_mode: bool,
}

/// Keep each object on one line for Unicode-aware log readers as well
/// as byte-oriented ones. Decoding JSON still recovers the exact string.
pub(crate) fn encode_line(value: &impl Serialize) -> io::Result<String> {
    use std::fmt::Write as _;
    let raw = serde_json::to_string(value).map_err(io::Error::other)?;
    if raw.as_bytes().iter().all(|&b| b < 0x7f) || !raw.chars().any(super::utils::terminal_control)
    {
        return Ok(raw);
    }
    let mut escaped = String::with_capacity(raw.len());
    for c in raw.chars() {
        if super::utils::terminal_control(c) {
            // All controls handled here belong to the Basic Multilingual Plane.
            write!(escaped, "\\u{:04x}", c as u32).expect("writing a String cannot fail");
        } else {
            escaped.push(c);
        }
    }
    Ok(escaped)
}

pub(crate) fn write_line(value: &impl Serialize) -> io::Result<()> {
    let mut line = encode_line(value)?;
    line.push('\n');
    let mut out = io::stdout().lock();
    out.write_all(line.as_bytes())?;
    out.flush()
}

pub fn emit_terminal_error(operation: &str, error: &str, kind: &str) -> io::Result<()> {
    write_line(&json!({
        "schema_version": SCHEMA_VERSION, "type": "result", "operation":operation, "status":"error",
        "bytes_total":0, "bytes_done":0, "bytes_transferred":0,
        "duration_secs":0.0, "error":error, "error_kind":kind,
    }))?;
    crate::config::mark_json_terminal_emitted();
    Ok(())
}

const MAX_ACTIVE_FILES: usize = 8;

#[derive(Serialize)]
struct ActiveFile<'a> {
    slot: usize,
    file: &'a str,
    file_size: u64,
    file_progress: u64,
    speed_bps: u64,
    bytes_skipped: u64,
    verifying: bool,
}

#[derive(Serialize)]
struct ProgressLine<'a> {
    r#type: &'static str,
    schema_version: u8,
    phase: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    backend: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    targets_total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback: Option<bool>,
    bytes_transferred: u64,
    files_found: u64,
    bytes_skipped: u64,
    operation: &'a str,
    bytes_done: u64,
    bytes_total: u64,
    percent: f64,
    speed_bps: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    eta_secs: Option<u64>,
    file: &'a str,
    file_size: u64,
    file_progress: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_count: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    active_files: Vec<ActiveFile<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    verification: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    items_done: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    items_total: Option<usize>,
    scanning: bool,
}

const EMIT_INTERVAL_MS: u128 = 200;

impl JsonProgress {
    pub fn new(total_bytes: u64) -> Self {
        Self {
            data: ProgressData::new(total_bytes),
            last_emit: None,
            finished: false,
            last_snapshot: None,
        }
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            current_bytes: self.data.current_bytes,
            total_bytes: self.data.total_bytes,
            items: self.data.items_processed,
            items_total: self.data.items_total,
            scanning: self.data.scanning,
            active: self.data.active_worker_count(),
            verifying: self.data.is_verifying(),
            verify_mode: self.data.verify_mode,
        }
    }

    fn emit_progress(&mut self) {
        let now = Instant::now();
        if let Some(last) = self.last_emit {
            if now.duration_since(last).as_millis() < EMIT_INTERVAL_MS {
                return;
            }
        }
        self.last_emit = Some(now);

        let speed_mib = self.data.calculate_speed();
        let speed_bps = (speed_mib * 1024.0 * 1024.0) as u64;
        let percent = self.data.percent();
        let eta_secs = self
            .data
            .estimate_eta()
            .filter(|_| percent < 100.0)
            .map(|d| d.as_secs());

        let state = OPERATION.lock();
        let Some(op) = state.as_ref() else {
            return;
        };
        let snapshot = self.snapshot();
        let active_files = self
            .data
            .workers
            .iter()
            .enumerate()
            .filter(|(_, worker)| worker.active)
            .take(MAX_ACTIVE_FILES)
            .map(|(slot, worker)| ActiveFile {
                slot,
                file: &worker.file_name,
                file_size: worker.file_size,
                file_progress: worker.progress,
                speed_bps: (worker.speed * 1_048_576.0) as u64,
                bytes_skipped: worker.skipped,
                verifying: worker.verifying,
            })
            .collect();
        let line = ProgressLine {
            command: Some(op.command),
            backend: op.target_backend,
            target_index: op.target_index,
            targets_total: op.target_index.map(|_| op.targets_total),
            fallback: op.target_fallback.then_some(true),
            bytes_transferred: self.data.transferred(),
            r#type: "progress",
            schema_version: SCHEMA_VERSION,
            phase: if self.data.scanning {
                "scanning"
            } else if self.data.finalizing() || percent >= 100.0 {
                // A completed data phase still awaits the command result.
                // Don't regress from finalizing to running on the last tick.
                "finalizing"
            } else {
                "running"
            },
            files_found: self.data.files_found,
            bytes_skipped: self.data.skipped_bytes,
            operation: &self.data.operation_type,
            bytes_done: self.data.current_bytes,
            bytes_total: self.data.total_bytes,
            percent: percent.clamp(0.0, 100.0),
            speed_bps,
            eta_secs,
            file: &self.data.current_file,
            file_size: self.data.current_file_size,
            active_count: (!self.data.workers.is_empty()).then_some(snapshot.active),
            active_files,
            verification: if snapshot.verifying {
                Some("verifying")
            } else if self.data.verify_mode && op.verify_requested {
                Some("pending")
            } else {
                None
            },
            file_progress: self
                .data
                .current_file_progress
                .min(self.data.current_file_size),
            items_done: Some(self.data.items_processed),
            items_total: self.data.items_total,
            scanning: self.data.scanning,
        };

        if write_line(&line).is_ok() {
            self.last_snapshot = Some(snapshot);
        }
    }
}

impl ProgressRenderer for JsonProgress {
    fn data_mut(&mut self) -> Option<&mut ProgressData> {
        Some(&mut self.data)
    }
    fn tick(&mut self) {
        if !self.finished && !self.data.operation_type.is_empty() {
            self.emit_progress();
        }
    }

    fn finish(&mut self) -> io::Result<()> {
        if self.finished {
            return Ok(());
        }
        // A throttled last tick can precede the final item or byte update.
        // Publish the completed snapshot before the terminal result.
        if self.last_snapshot != Some(self.snapshot()) {
            self.last_emit = None;
            self.emit_progress();
        }
        self.finished = true;

        record_phase(&self.data);
        Ok(())
    }

    fn finish_err(&mut self, _msg: &str) -> io::Result<()> {
        self.abandon();
        Ok(())
    }

    fn abandon(&mut self) {
        if !self.finished {
            self.finished = true;
            record_phase(&self.data);
        }
    }
}
