use crate::cli::Commands;
use crate::commands::copy::DestinationObservation;
use crate::ui::progress::{self, RendererKind};
use crate::ui::state::ProgressData;
use parking_lot::Mutex;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

// A renderer may cover just one target. Only the command knows whether every
// target and any subsequent move-source cleanup succeeded.
pub(super) struct Operation {
    pub(super) output: RendererKind,
    pair: Option<LocalPair>,
    pub(super) reports: usize,
    files_only: bool,
    pub(super) command: &'static str,
    pub(super) label: String,
    pub(super) started: Instant,
    pub(super) last_live: Option<Instant>,
    pub(super) dry_run: bool,
    pub(super) verify_requested: bool,
    pub(super) verified: bool,
    pub(super) phases: usize,
    pub(super) bytes: u64,
    pub(super) planned_bytes: u64,
    pub(super) transferred: u64,
    pub(super) renamed: u64,
    renames: usize,
    pub(super) reflink_bytes: u64,
    pub(super) skipped: u64,
    pub(super) reflinks: u64,
    pub(super) items_done: usize,
    pub(super) directories_prepared: usize,
    pub(super) items_total: Option<usize>,
    pub(super) remote_operands: usize,
    pub(super) targets_total: usize,
    pub(super) targets_failed: usize,
    pub(super) targets_attempted: usize,
    pub(super) target_index: Option<usize>,
    pub(super) target_fallback: bool,
    pub(super) target_backend: Option<&'static str>,
    pub(super) first_failure: Option<String>,
    pub(super) planned: usize,
    pub(super) backend: Option<&'static str>,
    pub(super) fallback_reasons: Vec<&'static str>,
}

pub(super) static OPERATION: Mutex<Option<Operation>> = Mutex::new(None);

pub fn begin_operation(args: &Commands) {
    let (command, label) = match args {
        Commands::Copy { .. } => ("copy", "Copying"),
        Commands::Move { .. } => ("move", "Moving"),
        Commands::Remove { .. } => ("remove", "Removing"),
        _ => return,
    };
    let output = progress::renderer_kind(
        crate::commands::remote_copy::progress_mode(args),
        args.is_quiet() || (args.is_interactive() && !args.is_force() && !args.is_yes()),
        crate::config::is_json_mode(),
    );
    if output == RendererKind::Silent {
        return;
    }
    *OPERATION.lock() = Some(Operation {
        output,
        reports: 0,
        files_only: true,
        pair: None,
        command,
        label: label.into(),
        started: Instant::now(),
        last_live: None,
        dry_run: args.is_dry_run(),
        verify_requested: args.is_verify(),
        verified: true,
        phases: 0,
        bytes: 0,
        planned_bytes: 0,
        transferred: 0,
        renamed: 0,
        renames: 0,
        reflink_bytes: 0,
        skipped: 0,
        reflinks: 0,
        items_done: 0,
        directories_prepared: 0,
        items_total: None,
        remote_operands: 0,
        targets_total: args.copy_move_args().map_or(0, |a| a.to.len()),
        targets_failed: 0,
        targets_attempted: 0,
        target_index: None,
        target_backend: None,
        target_fallback: false,
        first_failure: None,
        planned: 0,
        backend: None,
        fallback_reasons: Vec::new(),
    });
}

pub fn record_fallback(reason: &'static str) {
    if let Some(op) = OPERATION.lock().as_mut() {
        op.target_fallback = true;
        if !op.fallback_reasons.contains(&reason) {
            op.fallback_reasons.push(reason);
        }
    }
}

pub fn set_backend(backend: &'static str) {
    if let Some(op) = OPERATION.lock().as_mut() {
        op.target_backend = Some(backend);
        op.backend = Some(match op.backend {
            Some(previous) if previous != backend => "mixed",
            _ => backend,
        });
    }
}

/// Remote rm acknowledges operands. The peer does not report the number
/// or size of descendants, or whether an operand under -f was already absent.
pub fn plan_remote_removals(operands: usize) {
    if let Some(op) = OPERATION.lock().as_mut() {
        op.remote_operands = operands;
        op.items_total = Some(op.items_total.unwrap_or_default().saturating_add(operands));
    }
}

pub fn complete_remote_removal() {
    if let Some(op) = OPERATION.lock().as_mut() {
        op.items_done = op.items_done.saturating_add(1);
    }
}

pub fn record_directories(count: usize) {
    if count == 0 {
        return;
    }
    if let Some(op) = OPERATION.lock().as_mut().filter(|op| op.command == "copy") {
        op.directories_prepared = op.directories_prepared.saturating_add(count);
    }
}

pub fn start_target(index: usize) {
    if let Some(op) = OPERATION.lock().as_mut() {
        op.target_index = Some(index);
        op.target_backend = None;
        op.target_fallback = false;
        op.targets_attempted += 1;
    }
}

pub(super) fn record_phase(data: &ProgressData) {
    let mut state = OPERATION.lock();
    let Some(op) = state.as_mut() else { return };
    op.reports += 1;
    op.files_only &= data.files_only;
    if op.command == "copy" && op.targets_total == 0 && !data.operation_type.is_empty() {
        op.label.clone_from(&data.operation_type);
    }
    if data.items_total != Some(0) {
        op.verified &= data.verify_mode;
        op.phases += 1;
    }
    op.planned_bytes = op.planned_bytes.saturating_add(data.total_bytes);
    op.transferred = op.transferred.saturating_add(data.transferred());
    op.renamed = op.renamed.saturating_add(data.renamed_bytes);
    op.renames = op.renames.saturating_add(data.renames);
    op.reflink_bytes = op.reflink_bytes.saturating_add(data.reflink_bytes);
    op.bytes = op.bytes.saturating_add(data.current_bytes);
    op.skipped = op.skipped.saturating_add(data.skipped_bytes);
    op.reflinks = op.reflinks.saturating_add(data.reflink_count);
    op.items_done = op.items_done.saturating_add(data.items_processed);
    if let Some(count) = data.items_total {
        op.items_total = Some(op.items_total.unwrap_or(0).saturating_add(count));
    }
}

struct LocalPair {
    source: PathBuf,
    original_source: DestinationObservation,
    destination: PathBuf,
    original_destination: Option<DestinationObservation>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum EntryState {
    MatchesInitial,
    Absent,
    Unconfirmed,
}

impl EntryState {
    fn observe(path: &Path, initial: Option<&DestinationObservation>) -> Self {
        if initial.is_some_and(|entry| entry.matches_path(path).unwrap_or(false)) {
            Self::MatchesInitial
        } else if path
            .symlink_metadata()
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        {
            Self::Absent
        } else {
            Self::Unconfirmed
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct FileState {
    source: EntryState,
    destination: EntryState,
}

impl std::fmt::Display for FileState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self.source {
            EntryState::MatchesInitial => "Source kept. ",
            EntryState::Absent => "Source path absent. ",
            EntryState::Unconfirmed => "Check the source. ",
        })?;
        formatter.write_str(match self.destination {
            EntryState::MatchesInitial => "Original destination still present.",
            EntryState::Absent => "Destination absent.",
            EntryState::Unconfirmed => "Check the destination.",
        })
    }
}

pub fn observe_local_pair(sources: &[PathBuf], dest: &Path) {
    let [source] = sources else { return };
    let mut state = OPERATION.lock();
    let Some(op) = state
        .as_mut()
        .filter(|op| !op.dry_run && op.targets_total == 0)
    else {
        return;
    };
    if !source
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_file())
    {
        return;
    }
    let destination = match crate::core::destination::local_is_directory(dest) {
        Ok(true) => dest.join(source.file_name().unwrap_or_default()),
        Ok(false) => dest.to_owned(),
        Err(_) => return,
    };
    if let (Ok(Some(original_source)), Ok(original_destination)) = (
        DestinationObservation::capture_for_replacement(source),
        DestinationObservation::capture_for_replacement(&destination),
    ) {
        op.pair = Some(LocalPair {
            source: source.clone(),
            original_source,
            destination,
            original_destination,
        });
    }
}

impl Operation {
    pub(super) fn file_state(&self) -> Option<FileState> {
        let pair = self.pair.as_ref()?;
        Some(FileState {
            source: EntryState::observe(&pair.source, Some(&pair.original_source)),
            destination: EntryState::observe(&pair.destination, pair.original_destination.as_ref()),
        })
    }

    fn summary_data(&self) -> ProgressData {
        let mut data = ProgressData::new(self.planned_bytes);
        data.start_time = self.started;
        data.current_bytes = self.bytes;
        data.reflink_count = self.reflinks;
        data.reflink_bytes = self.reflink_bytes;
        data.skipped_bytes = self.skipped;
        data.renamed_bytes = self.renamed;
        data.renames = self.renames;
        data.items_processed = self.items_done;
        data.items_total = self.items_total;
        data.files_only = self.files_only;
        data.operation_type.clone_from(&self.label);
        data.verify_mode = self.verify_requested && self.verified && self.phases > 0;
        data
    }
}

#[derive(Clone, Copy)]
pub(super) struct Reported {
    pub active: usize,
    pub eta_secs: Option<u64>,
    pub finalizing: bool,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Context<'a> {
    pub backend: Option<&'a str>,
    pub target: Option<(usize, usize)>,
    pub fallback: bool,
    pub verify_requested: bool,
    pub reported: Option<Reported>,
}

pub(super) fn context() -> Context<'static> {
    OPERATION
        .lock()
        .as_ref()
        .map(|op| Context {
            backend: op.target_backend,
            target: op.target_index.map(|index| (index + 1, op.targets_total)),
            fallback: op.target_fallback,
            verify_requested: op.verify_requested,
            reported: None,
        })
        .unwrap_or_default()
}

pub fn live() -> bool {
    OPERATION
        .lock()
        .as_ref()
        .is_some_and(|op| op.output == RendererKind::Inline && !op.dry_run)
}

pub(super) fn styled_preview() -> bool {
    OPERATION
        .lock()
        .as_ref()
        .is_some_and(|op| op.output == RendererKind::Inline && op.dry_run)
        && progress::color_enabled_for_stdout()
}

pub fn finish_operation(error: Option<&anyhow::Error>) -> io::Result<bool> {
    let mut state = OPERATION.lock();
    let Some(op) = state.take() else {
        return Ok(false);
    };
    if op.dry_run && op.output != RendererKind::Json {
        return Ok(false);
    }
    let printed_error = match op.output {
        RendererKind::Json => {
            super::json::write_result(op, error)?;
            crate::config::mark_json_terminal_emitted();
            false
        }
        RendererKind::Inline => super::inline::write_summary(&op, &op.summary_data(), error)?,
        RendererKind::Plain
            if op.reports > 0
                || op.remote_operands > 0
                || (error.is_some() && op.pair.is_some()) =>
        {
            let data = op.summary_data();
            let mut line = if op.remote_operands > 0 && op.reports == 0 {
                let outcome = if error.is_none() { "Done" } else { "Stopped" };
                format!(
                    "{outcome}: {}/{} remote paths acknowledged in {}",
                    op.items_done,
                    op.remote_operands,
                    super::utils::format_elapsed(data.elapsed())
                )
            } else if error.is_none() {
                data.done_summary_line()
            } else {
                data.stopped_summary_line()
            };
            if op.directories_prepared > 0 {
                let count = op.directories_prepared;
                let noun = if count == 1 {
                    "directory"
                } else {
                    "directories"
                };
                line.push_str(&format!(" | {count} {noun} prepared"));
            }
            if op.remote_operands > 0 {
                line.push_str(" | remote sizes unknown");
            }
            if op.targets_total > 0 {
                line.push_str(&format!(" | {} targets attempted", op.targets_attempted));
            }
            let backend = super::inline::backend_name(op.backend);
            if !backend.is_empty() {
                line.push_str(" | ");
                line.push_str(backend);
                if !op.fallback_reasons.is_empty() {
                    line.push_str(" (fallback)");
                }
            }
            if let Some(status) = error.and_then(|_| op.file_state()) {
                line.push_str(&format!(" | {status}"));
            }
            writeln!(io::stdout().lock(), "{line}")?;
            false
        }
        _ => false,
    };
    drop(state);
    Ok(printed_error)
}
