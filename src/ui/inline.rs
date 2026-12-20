mod layout;
mod style;
mod watch;
pub(super) use layout::backend_name;
pub(crate) use watch::Watch;

use crate::ui::operation::{self, Operation};
use crate::ui::progress::{self, ProgressRenderer};
use crate::ui::state::ProgressData;
use crate::ui::utils::{cells, compact_bytes, format_elapsed, terminal_text};
use crossterm::{
    cursor::MoveUp,
    queue,
    terminal::{Clear, ClearType},
};
use parking_lot::Mutex;
use std::io::{self, IsTerminal, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};
use style::{Ink, Row, Theme};

const SHOW_AFTER: Duration = Duration::from_millis(220);
const MAX_LIVE_COLUMNS: u16 = 96;

#[derive(Default)]
struct Region {
    dimensions: Option<(u16, u16)>,
    previous: Vec<String>,
    paused: bool,
}

impl Region {
    fn clear(&mut self) -> io::Result<()> {
        self.previous.clear();
        if self.dimensions.take().is_some() && progress::foreground() {
            let mut out = io::stdout().lock();
            out.write_all(b"\r ")?;
            queue!(out, Clear(ClearType::FromCursorDown))?;
            out.write_all(b"\r")?;
            out.flush()?;
        }
        Ok(())
    }

    fn draw(&mut self, lines: Vec<String>, dimensions: (u16, u16)) -> io::Result<()> {
        if self.paused || !progress::foreground() || lines.is_empty() {
            return Ok(());
        }
        let resized = self
            .dimensions
            .is_some_and(|previous| previous != dimensions);
        let mut frame = Vec::with_capacity(512);
        let changed = self.changes(&mut frame, &lines, resized)?;
        if !changed {
            return Ok(());
        }
        let mut out = io::stdout().lock();
        self.dimensions = Some(dimensions);
        self.previous = lines;
        out.write_all(&frame)?;
        out.flush()
    }

    fn changes(&self, frame: &mut Vec<u8>, lines: &[String], resized: bool) -> io::Result<bool> {
        let shrank = lines.len() < self.previous.len();
        let last = if resized || shrank {
            lines.len().checked_sub(1)
        } else {
            lines
                .iter()
                .enumerate()
                .rfind(|(index, line)| self.previous.get(*index) != Some(*line))
                .map(|(index, _)| index)
        };
        let Some(last) = last else {
            return Ok(false);
        };
        frame.push(b'\r');
        for (index, line) in lines.iter().take(last + 1).enumerate() {
            if index > 0 {
                frame.extend_from_slice(b"\r\n");
            }
            if resized {
                queue!(frame, Clear(ClearType::CurrentLine))?;
            } else if self.previous.get(index) == Some(line) && index != last {
                continue;
            }
            frame.extend_from_slice(line.as_bytes());
            if index == last && (shrank || resized) {
                queue!(frame, Clear(ClearType::FromCursorDown))?;
            } else if !resized {
                queue!(frame, Clear(ClearType::UntilNewLine))?;
            }
        }
        frame.push(b'\r');
        if last > 0 {
            queue!(frame, MoveUp(last as u16))?;
        }
        Ok(true)
    }
}

#[derive(Default)]
struct Surface {
    theme: Option<Theme>,
    region: Arc<Mutex<Region>>,
    #[cfg(unix)]
    signals: Option<crate::ui::suspend::SuspendHandler>,
}

impl Surface {
    fn render(
        &mut self,
        data: &ProgressData,
        context: operation::Context,
        waiting: bool,
    ) -> io::Result<()> {
        let (columns, height) = progress::dimensions();
        if columns < 15 || height < 2 || !progress::foreground() {
            return self.region.lock().clear();
        }
        if self.theme.is_none() {
            self.theme = Some(Theme::new(progress::color_enabled_for_stdout()));
            #[cfg(unix)]
            {
                let region = self.region.clone();
                self.signals = crate::ui::suspend::SuspendHandler::install(move |paused| {
                    let mut region = region.lock();
                    region.paused = paused;
                    if paused {
                        let _ = region.clear();
                    }
                })
                .ok();
            }
        }
        let theme = self
            .theme
            .as_ref()
            .expect("initialized on first live frame");
        let width = usize::from(columns.min(MAX_LIVE_COLUMNS) - 1);
        if waiting {
            let row = layout::waiting(data, context, width);
            return self
                .region
                .lock()
                .draw(vec![row.paint(theme, width)], (columns, height));
        }
        let budget = usize::from(height.saturating_sub(2).max(1).min(height / 2 + 1));
        let lines = layout::rows(data, context, theme, width, budget)
            .into_iter()
            .map(|line| line.paint(theme, width))
            .collect();
        self.region.lock().draw(lines, (columns, height))
    }

    fn clear(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        drop(self.signals.take());
        self.region.lock().clear()
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        let _ = self.clear();
    }
}

pub struct InlineProgress {
    data: ProgressData,
    waiting: bool,
    continuing: bool,
    surface: Surface,
    finished: bool,
}

impl InlineProgress {
    pub fn new(total_bytes: u64) -> Self {
        let continuing = operation::OPERATION
            .lock()
            .as_ref()
            .and_then(|op| op.last_live)
            .is_some_and(|when| when.elapsed() < SHOW_AFTER);
        Self {
            data: ProgressData::new(total_bytes),
            waiting: false,
            continuing,
            surface: Surface::default(),
            finished: false,
        }
    }

    pub(super) fn waiting(label: &'static str) -> Self {
        let mut progress = Self::new(0);
        if let Some(op) = operation::OPERATION.lock().as_ref() {
            progress.data.start_time = op.started;
        }
        progress.data.operation_type = label.into();
        progress.waiting = true;
        progress
    }

    fn complete(&mut self) -> io::Result<()> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        let cleared = self.surface.clear();
        if self.surface.theme.is_some() {
            if let Some(op) = operation::OPERATION.lock().as_mut() {
                op.last_live = Some(Instant::now());
            }
        }
        if !self.waiting {
            operation::record_phase(&self.data);
        }
        cleared
    }
}

impl ProgressRenderer for InlineProgress {
    fn data_mut(&mut self) -> Option<&mut ProgressData> {
        Some(&mut self.data)
    }
    fn tick(&mut self) {
        let elapsed = self.data.elapsed();
        if self.finished || self.data.operation_type.is_empty() {
            return;
        }
        if !self.continuing && self.surface.theme.is_none() {
            let delay = if self.waiting || self.data.percent() >= 90.0 {
                Duration::from_millis(500)
            } else {
                SHOW_AFTER
            };
            if elapsed < delay {
                return;
            }
        }
        if !self.waiting {
            self.data.calculate_speed();
        }
        let _ = self
            .surface
            .render(&self.data, operation::context(), self.waiting);
    }
    fn finish(&mut self) -> io::Result<()> {
        self.complete()
    }
    fn abandon(&mut self) {
        let _ = self.complete();
    }
}

struct Receipt<'a> {
    title: &'a str,
    count: String,
    bytes: Option<u64>,
    targets: usize,
    reflinks: u64,
    skipped: u64,
    renamed: bool,
    requested: bool,
    verified: bool,
    backend: Option<&'a str>,
    fallback: bool,
    elapsed: Option<Duration>,
    average: Option<u64>,
}

impl Receipt<'_> {
    fn row(&self, width: usize) -> Row {
        let mut row = Row::default();
        row.push(Ink::Good, format!("  ✓ {}", self.title));
        let backend = layout::backend_name(self.backend);
        let remote = !backend.is_empty() && backend != "Local";
        let show_algorithm = width >= 48
            && (!remote || row.width + 6 + cells(backend) + cells("BLAKE3 verified") <= width);
        let verify = if self.verified {
            if show_algorithm {
                "BLAKE3 verified"
            } else {
                "verified"
            }
        } else if self.requested && self.renamed {
            if width >= 48 {
                "rename not hashed"
            } else {
                "not hashed"
            }
        } else {
            ""
        };
        let reserve = if verify.is_empty() {
            0
        } else {
            cells(verify) + 3
        };
        let status_limit = width.saturating_sub(reserve);
        let backend_label = if remote {
            layout::route_label(
                backend,
                self.fallback,
                status_limit.saturating_sub(row.width + 3),
            )
        } else {
            String::new()
        };
        let room = if backend_label.is_empty() {
            status_limit
        } else {
            status_limit.saturating_sub(cells(&backend_label) + 3)
        };
        if row.width + cells(&self.count) <= room {
            row.push(Ink::Text, &self.count);
        }
        let mut append = |ink, text: String, limit| {
            if row.width + cells(&text) + 3 <= limit {
                row.push(Ink::Track, " · ");
                row.push(ink, text);
            }
        };
        if let Some(bytes) = self.bytes {
            append(Ink::Text, compact_bytes(bytes), room);
        }
        if self.targets > 0 {
            let targets = self.targets;
            append(
                Ink::Text,
                format!("{targets} target{}", if targets == 1 { "" } else { "s" }),
                room,
            );
        }
        if self.reflinks > 0 {
            append(Ink::Shade, format!("{} cloned", self.reflinks), room);
        }
        if self.skipped != 0 {
            append(
                Ink::Shade,
                format!("{} skipped", compact_bytes(self.skipped)),
                room,
            );
        }
        if self.renamed && !self.requested {
            append(Ink::Shade, "renamed".to_owned(), room);
        }
        if let Some(elapsed) = self.elapsed {
            append(Ink::Text, format_elapsed(elapsed), room);
            if let Some(speed) = self.average.filter(|_| elapsed >= SHOW_AFTER) {
                append(Ink::Text, format!("avg {}/s", compact_bytes(speed)), room);
            }
        }
        if !backend_label.is_empty() {
            append(Ink::Shade, backend_label, status_limit);
        }
        if !verify.is_empty() && row.width + cells(verify) + 3 <= width {
            row.push(Ink::Track, " · ");
            row.push(if self.verified { Ink::Good } else { Ink::Shade }, verify);
        }
        row
    }
}

fn success_line(op: &Operation, data: &ProgressData, width: usize) -> Row {
    let only_remote_removal = op.remote_operands > 0 && op.reports == 0;
    let only_directories = op.directories_prepared > 0 && data.items_processed == 0;
    let reused_file = op.command == "copy"
        && data.files_only
        && data.items_processed == 1
        && op.skipped > 0
        && op.skipped == data.current_bytes;
    let verb = match op.command {
        _ if only_directories => "Prepared",
        _ if reused_file => "Reused",
        "move" => "Moved",
        "remove" if only_remote_removal => "Acknowledged",
        "remove" => "Removed",
        _ if op.label.starts_with("Uploading") => "Uploaded",
        _ if op.label.starts_with("Downloading") => "Downloaded",
        _ => "Copied",
    };
    if !only_directories
        && op.remote_operands == 0
        && (op.reports == 0 || data.items_total == Some(0))
    {
        let mut empty = Row::default();
        empty.push(Ink::Shade, "  No items selected");
        return empty;
    }
    let count = data.items_processed;
    let noun = if only_remote_removal {
        "remote path"
    } else if op.command == "copy" && data.files_only {
        "file"
    } else {
        "item"
    };
    let count_text = if only_directories {
        let directories = op.directories_prepared;
        let noun = if directories == 1 {
            "directory"
        } else {
            "directories"
        };
        format!(" {directories} {noun}")
    } else {
        format!(" {count} {noun}{}", if count == 1 { "" } else { "s" })
    };
    Receipt {
        title: verb,
        count: count_text,
        bytes: (op.remote_operands == 0 && !only_directories).then_some(data.current_bytes),
        targets: op.targets_total,
        reflinks: op.reflinks,
        skipped: if reused_file { 0 } else { op.skipped },
        renamed: data.renames > 0,
        requested: op.verify_requested,
        verified: data.verify_mode,
        backend: op.backend,
        fallback: !op.fallback_reasons.is_empty(),
        elapsed: Some(data.elapsed()),
        average: (op.transferred > 0)
            .then(|| data.average_bytes_per_sec().unwrap_or_default() as u64),
    }
    .row(width)
}

pub(super) fn write_summary(
    op: &Operation,
    data: &ProgressData,
    error: Option<&anyhow::Error>,
) -> io::Result<bool> {
    let (columns, _) = progress::dimensions();
    let width = usize::from(columns.saturating_sub(1)).max(15);
    if let Some(error) = error {
        if !io::stderr().is_terminal() {
            return Ok(false);
        }
        let theme = Theme::new(progress::color_enabled_for_stdout());
        let cancelled = crate::output::error_kind_from(error) == "cancelled";
        let mut title = Row::default();
        if cancelled {
            title.push(Ink::Bad, "  × Cancelled");
            if op.bytes > 0 {
                title.push(
                    Ink::Shade,
                    format!(" · {} processed", compact_bytes(op.bytes)),
                );
            }
        } else {
            title.push(Ink::Bad, "  ✗ ");
            title.push(Ink::Text, terminal_text(&format!("{error:#}")).into_owned());
        }
        let mut out = io::stderr().lock();
        writeln!(out, "{}", title.paint(&theme, usize::MAX))?;
        if let Some(status) = op.file_state() {
            writeln!(out, "    {status}")?;
        } else if op.items_done > 0 {
            writeln!(
                out,
                "    {} completed. Check partial results.",
                op.items_done
            )?;
        }
        return Ok(true);
    }
    let theme = Theme::new(progress::color_enabled_for_stdout());
    let summary = success_line(op, data, width);
    writeln!(io::stdout().lock(), "{}", summary.paint(&theme, width))?;
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_repaint_only_changed_rows_with_relative_moves() {
        let region = Region {
            previous: vec!["old".into(), "metadata".into(), "worker".into()],
            ..Region::default()
        };
        let mut frame = Vec::new();
        assert!(!region.changes(&mut frame, &region.previous, false).unwrap());
        assert!(frame.is_empty());
        let mut next = region.previous.clone();
        next[0] = "new".into();
        assert!(region.changes(&mut frame, &next, false).unwrap());
        assert_eq!(frame, b"\rnew\x1b[K\r");
        frame.clear();
        assert!(region.changes(&mut frame, &next[..2], false).unwrap());
        assert!(frame.ends_with(b"metadata\x1b[J\r\x1b[1A"));
        frame.clear();
        assert!(region.changes(&mut frame, &next, true).unwrap());
        assert!(frame.ends_with(b"worker\x1b[J\r\x1b[2A"));
        assert!(!frame.windows(4).any(|part| part == b"\x1b[2J"));
    }
}
