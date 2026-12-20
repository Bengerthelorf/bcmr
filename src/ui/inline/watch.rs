use super::{layout, progress, Receipt, Surface, Theme, SHOW_AFTER};
use crate::ui::operation::{Context, Reported};
use crate::ui::state::{ProgressData, STALL};
use crate::ui::utils::{format_bytes, format_elapsed};
use serde_json::Value;
use std::io::{self, Write};
use std::time::{Duration, Instant};

pub(crate) struct Watch {
    surface: Surface,
    started: Instant,
    latest: Option<(Instant, Value)>,
}

fn count(value: &Value) -> Option<usize> {
    value.as_u64()?.try_into().ok()
}

fn speed(event: &Value) -> f64 {
    event["speed_bps"].as_u64().unwrap_or_default() as f64 / 1_048_576.0
}

fn snapshot<'a>(event: &'a Value, data: &mut ProgressData) -> Context<'a> {
    let label = event["operation"].as_str().unwrap_or_default();
    data.operation_type = match label.trim_end_matches(" (serve)") {
        name @ ("Copying" | "Uploading" | "Downloading" | "Transferring" | "Moving"
        | "Removing") => name.to_owned(),
        _ => "Working".into(),
    };
    data.scanning = event["phase"] == "scanning" || event["scanning"] == true;
    data.files_found = event["files_found"].as_u64().unwrap_or_default();
    data.total_bytes = event["bytes_total"].as_u64().unwrap_or_default();
    data.current_bytes = event["bytes_done"].as_u64().unwrap_or_default();
    data.items_processed = count(&event["items_done"]).unwrap_or_default();
    data.items_total = count(&event["items_total"]);
    data.files_only = event["command"] == "copy";
    data.current_file = event["file"].as_str().unwrap_or_default().to_owned();
    data.last_speed = speed(event);
    data.verifying = usize::from(event["verification"] == "verifying");
    data.verify_mode = data.verifying > 0 || event["verification"] == "pending";
    if let Some(files) = event["active_files"].as_array() {
        for file in files.iter().take(layout::MAX_WORKERS) {
            let name = file["file"].as_str().unwrap_or_default();
            let size = file["file_size"].as_u64().unwrap_or_default();
            let slot = data.start_worker(name, size);
            let worker = &mut data.workers[slot];
            worker.progress = file["file_progress"].as_u64().unwrap_or_default().min(size);
            worker.speed = speed(file);
            worker.verifying = file["verifying"] == true;
        }
    }
    let active = count(&event["active_count"])
        .unwrap_or_default()
        .max(data.workers.len());
    data.parallel_total = active;
    Context {
        backend: event["backend"].as_str(),
        target: count(&event["target_index"])
            .and_then(|index| index.checked_add(1))
            .zip(count(&event["targets_total"]))
            .filter(|(index, total)| index <= total),
        fallback: event["fallback"] == true,
        verify_requested: data.verify_mode,
        reported: Some(Reported {
            active,
            eta_secs: event["eta_secs"].as_u64(),
            finalizing: event["phase"] == "finalizing",
        }),
    }
}

impl Watch {
    pub(crate) fn new() -> Self {
        Self {
            surface: Surface::default(),
            started: Instant::now(),
            latest: None,
        }
    }

    pub(crate) fn update(&mut self, event: Value) {
        match event["type"].as_str() {
            Some("progress") => self.latest = Some((Instant::now(), event)),
            Some("target") => self.latest = None,
            _ => {}
        }
    }

    pub(crate) fn refresh(&mut self) -> io::Result<()> {
        if self.started.elapsed() < SHOW_AFTER {
            return Ok(());
        }
        let mut data = ProgressData::new(0);
        data.start_time = self.started;
        if let Some((_, event)) = self.latest.as_ref().filter(|(at, _)| at.elapsed() < STALL) {
            let context = snapshot(event, &mut data);
            self.surface.render(&data, context, false)
        } else {
            data.operation_type = "Waiting for job update".into();
            self.surface.render(&data, Context::default(), true)
        }
    }

    pub(crate) fn write_success(live: Option<Self>, event: &Value) -> io::Result<()> {
        let width = if let Some(mut watch) = live {
            watch.surface.clear()?;
            usize::from(progress::dimensions().0.saturating_sub(1)).max(15)
        } else {
            0
        };
        let preview = event["dry_run"] == true;
        let (items, bytes) = if preview {
            (
                count(&event["items_planned"]),
                event["bytes_planned"].as_u64(),
            )
        } else {
            (count(&event["items_done"]), event["bytes_total"].as_u64())
        };
        let directories = count(&event["directories_prepared"]).unwrap_or_default();
        let only_directories = directories > 0 && items.unwrap_or_default() == 0;
        let quantity = match (items, only_directories) {
            (_, true) if directories == 1 => "1 directory".into(),
            (_, true) => format!("{directories} directories"),
            (Some(1), _) => "1 item".into(),
            (Some(total), _) => format!("{total} items"),
            (None, _) => String::new(),
        };
        let receipt = Receipt {
            title: if preview {
                "Preview"
            } else if width < 48 {
                "Done"
            } else {
                "Job complete"
            },
            count: if width == 0 || quantity.is_empty() {
                quantity
            } else {
                format!(" · {quantity}")
            },
            bytes: bytes.filter(|_| !only_directories && event["bytes_complete"] != false),
            targets: count(&event["targets_total"]).unwrap_or_default(),
            reflinks: event["reflink_count"].as_u64().unwrap_or_default(),
            skipped: event["bytes_skipped"].as_u64().unwrap_or_default(),
            renamed: event["bytes_renamed"].as_u64().is_some_and(|size| size > 0),
            requested: event["verification_requested"] == true,
            verified: !preview && !only_directories && event["verified"] == true,
            backend: event["backend"].as_str(),
            fallback: event["fallback_reasons"]
                .as_array()
                .is_some_and(|reasons| !reasons.is_empty()),
            elapsed: event["duration_secs"]
                .as_f64()
                .and_then(|secs| Duration::try_from_secs_f64(secs).ok()),
            average: event["avg_speed_bps"].as_u64().filter(|speed| *speed > 0),
        };
        if width == 0 {
            return receipt.write_plain_job();
        }
        let theme = Theme::new(progress::color_enabled_for_stdout());
        writeln!(
            io::stdout().lock(),
            "{}",
            receipt.row(width).paint(&theme, width)
        )
    }
}

impl Receipt<'_> {
    fn write_plain_job(&self) -> io::Result<()> {
        let elapsed = self
            .elapsed
            .map(format_elapsed)
            .unwrap_or_else(|| "unknown time".into());
        let amount = self.bytes.map(|bytes| format_bytes(bytes as f64));
        let mut fields = vec![format!(
            "{}: {} in {elapsed}",
            self.title,
            amount.as_deref().unwrap_or(if self.count.is_empty() {
                "size unknown"
            } else {
                &self.count
            })
        )];
        if amount.is_some() && !self.count.is_empty() {
            fields.push(self.count.clone());
        }
        if self.verified {
            fields.push("verified".into());
        } else if self.renamed && self.requested {
            fields.push("rename not hashed".into());
        }
        let backend = layout::backend_name(self.backend);
        if !backend.is_empty() {
            fields.push(layout::route_label(backend, self.fallback, usize::MAX));
        }
        writeln!(io::stdout().lock(), "{}", fields.join(" | "))
    }
}
