use crate::cli::ProgressMode;
use crate::ui::inline::InlineProgress;
use crate::ui::json::JsonProgress;
use crate::ui::state::ProgressData;
use std::io::{self, IsTerminal};

pub trait ProgressRenderer: Send {
    fn data_mut(&mut self) -> Option<&mut ProgressData>;
    fn finish(&mut self) -> io::Result<()>;
    fn finish_err(&mut self, _msg: &str) -> io::Result<()> {
        self.finish()
    }

    // Renderers share one accounting model. Rendering is driven by the
    // ticker, independent of packet size or how many files complete per tick.
    fn set_total_items(&mut self, total: usize) {
        if let Some(d) = self.data_mut() {
            d.items_total = Some(total);
        }
    }
    fn inc_items_processed(&mut self) {
        if let Some(d) = self.data_mut() {
            d.items_processed += 1;
        }
    }
    fn set_current_file(&mut self, name: &str, size: u64) {
        if let Some(d) = self.data_mut() {
            d.set_file(name, size, 0);
        }
    }
    fn inc_current(&mut self, delta: u64) {
        if let Some(d) = self.data_mut() {
            d.current_bytes = d.current_bytes.saturating_add(delta);
            d.current_file_progress = d
                .current_file_progress
                .saturating_add(delta)
                .min(d.current_file_size);
        }
    }
    fn inc_skipped(&mut self, delta: u64) {
        if let Some(d) = self.data_mut() {
            d.inc_skipped(delta);
        }
    }
    fn set_operation_type(&mut self, operation: &str) {
        if let Some(d) = self.data_mut() {
            operation.clone_into(&mut d.operation_type);
            d.files_only = !matches!(operation, "Removing" | "Moving");
        }
    }
    fn set_total_bytes(&mut self, total: u64) {
        if let Some(d) = self.data_mut() {
            d.total_bytes = total;
        }
    }
    fn set_scanning(&mut self, scanning: bool) {
        if let Some(d) = self.data_mut() {
            d.scanning = scanning;
        }
    }
    fn set_files_found(&mut self, count: u64) {
        if let Some(d) = self.data_mut() {
            d.files_found = count;
        }
    }
    fn set_parallel_mode(&mut self, worker_count: usize) {
        if self.needs_tick() {
            if let Some(data) = self.data_mut() {
                data.init_workers(worker_count);
            }
        }
    }
    fn finish_worker(&mut self, slot: usize) {
        if let Some(d) = self.data_mut() {
            d.finish_worker(slot);
        }
    }
    fn set_verify_mode(&mut self, on: bool) {
        if let Some(d) = self.data_mut() {
            d.verify_mode = on;
        }
    }
    fn inc_reflink(&mut self, bytes: u64) {
        if let Some(d) = self.data_mut() {
            d.reflink_count += 1;
            d.reflink_bytes = d.reflink_bytes.saturating_add(bytes);
        }
    }
    fn needs_tick(&self) -> bool {
        true
    }
    fn tick(&mut self) {}
    fn abandon(&mut self) {}
}

pub(super) struct SilentProgress;
impl ProgressRenderer for SilentProgress {
    fn data_mut(&mut self) -> Option<&mut ProgressData> {
        None
    }
    fn needs_tick(&self) -> bool {
        false
    }
    fn finish(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct PlainTextProgress(Option<ProgressData>);

impl ProgressRenderer for PlainTextProgress {
    fn data_mut(&mut self) -> Option<&mut ProgressData> {
        self.0.as_mut()
    }

    fn needs_tick(&self) -> bool {
        false
    }

    fn finish(&mut self) -> io::Result<()> {
        self.abandon();
        Ok(())
    }

    fn abandon(&mut self) {
        if let Some(data) = self.0.take() {
            crate::ui::operation::record_phase(&data);
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum RendererKind {
    Json,
    Silent,
    Plain,
    Inline,
}

pub(crate) fn color_disabled_by_env() -> bool {
    std::env::var_os("NO_COLOR")
        .map(|value| !value.is_empty())
        .unwrap_or(false)
}

pub(crate) fn terminal_controls_disabled_by_env() -> bool {
    #[cfg(windows)]
    if !crossterm::ansi_support::supports_ansi() {
        return true;
    }
    matches!(
        std::env::var("TERM").as_deref(),
        Ok("dumb" | "unknown" | "")
    )
}

pub(crate) fn color_enabled_for_stdout() -> bool {
    std::io::stdout().is_terminal()
        && !color_disabled_by_env()
        && !terminal_controls_disabled_by_env()
}

pub(super) fn foreground() -> bool {
    #[cfg(unix)]
    {
        let group = unsafe { libc::tcgetpgrp(libc::STDOUT_FILENO) };
        group <= 0 || group == unsafe { libc::getpgrp() }
    }
    #[cfg(not(unix))]
    true
}

pub(super) fn dimensions() -> (u16, u16) {
    terminal_size::terminal_size_of(std::io::stdout())
        .map(|(width, height)| (width.0, height.0))
        .unwrap_or_default()
}

fn select_renderer(
    mode: ProgressMode,
    silent: bool,
    json: bool,
    interactive: bool,
    (width, height): (u16, u16),
) -> RendererKind {
    if json {
        RendererKind::Json
    } else if silent || mode == ProgressMode::Off {
        RendererKind::Silent
    } else if mode == ProgressMode::Plain || !interactive || width < 26 || height < 3 {
        RendererKind::Plain
    } else {
        RendererKind::Inline
    }
}

pub(crate) fn renderer_kind(mode: ProgressMode, silent: bool, json: bool) -> RendererKind {
    let interactive = !json
        && !silent
        && !matches!(mode, ProgressMode::Plain | ProgressMode::Off)
        && std::io::stdout().is_terminal()
        && foreground()
        && !terminal_controls_disabled_by_env();
    let size = if interactive { dimensions() } else { (0, 0) };
    select_renderer(mode, silent, json, interactive, size)
}

pub fn create_renderer(
    total_bytes: u64,
    mode: ProgressMode,
    silent: bool,
    json: bool,
) -> io::Result<Box<dyn ProgressRenderer>> {
    match renderer_kind(mode, silent, json) {
        RendererKind::Json => Ok(Box::new(JsonProgress::new(total_bytes))),
        RendererKind::Silent => Ok(Box::new(SilentProgress)),
        RendererKind::Plain => Ok(Box::new(PlainTextProgress(Some(ProgressData::new(
            total_bytes,
        ))))),
        RendererKind::Inline => Ok(Box::new(InlineProgress::new(total_bytes))),
    }
}

#[cfg(test)]
mod tests {
    use super::{select_renderer, RendererKind};
    use crate::cli::ProgressMode;

    #[test]
    fn json_and_silent_have_stable_precedence() {
        assert_eq!(
            select_renderer(ProgressMode::Off, true, true, false, (1, 1)),
            RendererKind::Json
        );
        assert_eq!(
            select_renderer(ProgressMode::Auto, true, false, true, (80, 24)),
            RendererKind::Silent
        );
    }

    #[test]
    fn live_modes_share_one_inline_renderer_and_safe_fallbacks() {
        for mode in [ProgressMode::Auto, ProgressMode::Tui, ProgressMode::Inline] {
            for (size, interactive, expected) in [
                ((100, 24), true, RendererKind::Inline),
                ((38, 6), true, RendererKind::Inline),
                ((100, 24), false, RendererKind::Plain),
                ((25, 2), true, RendererKind::Plain),
                ((0, 0), true, RendererKind::Plain),
            ] {
                assert_eq!(
                    select_renderer(mode, false, false, interactive, size),
                    expected
                );
            }
        }
        assert_eq!(
            select_renderer(ProgressMode::Plain, false, false, true, (80, 24)),
            RendererKind::Plain
        );
        assert_eq!(
            select_renderer(ProgressMode::Off, false, false, true, (80, 24)),
            RendererKind::Silent
        );
    }
}
