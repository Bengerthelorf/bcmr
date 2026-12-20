use super::style::{Ink, Row, Theme};
use crate::ui::operation::Context;
use crate::ui::state::{ProgressData, WorkerState};
use crate::ui::utils::{cells, clip_name, compact_bytes, format_eta};
use unicode_segmentation::UnicodeSegmentation;

const SPINNER: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
pub(super) const MAX_WORKERS: usize = 6;
const RATE_WIDTH: usize = 13;

pub(in crate::ui) fn backend_name(backend: Option<&str>) -> &'static str {
    match backend {
        Some("local") => "Local",
        Some("ssh") => "SSH",
        Some("serve") => "SSH (serve)",
        Some("direct") => "Direct",
        Some("sftp") => "SFTP",
        Some("mixed") => "Mixed",
        _ => "",
    }
}

pub(super) fn route_label(backend: &str, fallback: bool, room: usize) -> String {
    if backend.is_empty() {
        return String::new();
    }
    if fallback && cells(backend) + cells(" (fallback)") <= room {
        return format!("{backend} (fallback)");
    }
    if cells(backend) <= room {
        return backend.to_owned();
    }
    if backend == "SSH (serve)" && cells("SSH/serve") <= room {
        return "SSH/serve".to_owned();
    }
    String::new()
}

fn rate(speed: f64) -> String {
    if speed > 0.0 {
        format!("{}/s", compact_bytes((speed * 1_048_576.0).round() as u64))
    } else {
        "—".to_owned()
    }
}

fn amount(data: &ProgressData) -> String {
    if data.scanning {
        return format!("{} found", data.files_found);
    }
    if data.operation_type == "Removing" || data.total_bytes == 0 {
        return format!(
            "{} / {} items",
            data.items_processed,
            data.items_total.unwrap_or_default()
        );
    }
    let current = compact_bytes(data.current_bytes);
    let total = compact_bytes(data.total_bytes);
    if let (Some((value, unit)), Some((_, total_unit))) =
        (current.split_once(' '), total.split_once(' '))
    {
        if unit == total_unit {
            return format!("{value} / {total}");
        }
    }
    format!("{current} / {total}")
}

fn heading(text: &str, tick: usize) -> Row {
    let mut row = Row::default();
    row.push(Ink::Accent, format!("  {} ", SPINNER[tick % SPINNER.len()]));
    row.push(Ink::Title, text);
    row
}

pub(super) fn waiting(data: &ProgressData, context: Context, width: usize) -> Row {
    let elapsed = data.elapsed();
    let mut row = heading(data.label(), (elapsed.as_millis() / 100) as usize);
    let time = format_eta(elapsed.as_secs());
    if let Some((index, total)) = context.target {
        let target = format!(" · target {index}/{total}");
        if row.width + cells(&target) + cells(&time) + 2 <= width {
            row.push(Ink::Shade, target);
        }
    }
    if row.width + cells(&time) + 2 <= width {
        row.push(Ink::Shade, format!("  {time}"));
    }
    row
}

fn join_line(row: &mut Row, left: &str, right: &str, width: usize) {
    row.push(Ink::Text, left);
    if row.width + 2 + cells(right) <= width {
        row.align(width, Ink::Shade, right);
    }
}

fn worker_labels(visible: &[&WorkerState], width: usize) -> Vec<String> {
    let mut labels: Vec<_> = visible
        .iter()
        .map(|worker| {
            let path = worker.file_name.as_str();
            let name = if cells(path) <= width {
                path
            } else {
                path.rsplit('/').next().unwrap_or(path)
            };
            clip_name(name, width)
        })
        .collect();
    if width < 4 {
        return labels;
    }

    let mut shared = [None; MAX_WORKERS];
    for (index, worker) in visible.iter().enumerate() {
        let path = &worker.file_name;
        shared[index] = visible
            .iter()
            .zip(&labels)
            .filter(|(other, label)| other.file_name != *path && **label == labels[index])
            .map(|(other, _)| {
                path.graphemes(true)
                    .zip(other.file_name.graphemes(true))
                    .take_while(|(left, right)| left == right)
                    .map(|(part, _)| part.len())
                    .sum::<usize>()
            })
            .min();
    }
    for (index, label) in labels.iter_mut().enumerate() {
        let Some(offset) = shared[index] else {
            continue;
        };
        let path = &visible[index].file_name;
        *label = if offset > 0 && offset < path.len() {
            format!("…{}", clip_name(&path[offset..], width - 1))
        } else {
            clip_name(path, width)
        };
    }
    labels
}

fn append_worker_rows(
    lines: &mut Vec<Row>,
    visible: &[&WorkerState],
    width: usize,
    show_speed: bool,
    theme: &Theme,
) {
    let bar = if show_speed && width < 53 {
        5
    } else if width >= 39 {
        (width / 6).clamp(6, 20)
    } else {
        0
    };
    let rate_width = if show_speed { RATE_WIDTH } else { 0 };
    let name_width = width.saturating_sub(5 + bar + 6 + rate_width + 2);
    let labels = worker_labels(visible, name_width);
    for (index, (worker, label)) in visible.iter().zip(labels).enumerate() {
        let end = index + 1 == visible.len();
        let mut row = Row::default();
        row.push(Ink::Track, if end { "  └─ " } else { "  ├─ " });
        row.push(Ink::Text, label);
        let percent = if worker.file_size > 0 {
            (100u128 * worker.progress as u128 / worker.file_size as u128).min(100) as usize
        } else {
            0
        };
        let bar_start = width.saturating_sub(rate_width + 6 + bar);
        row.spaces(bar_start.saturating_sub(row.width));
        if bar > 0 {
            theme.bar(&mut row, bar, percent, true);
        }
        if worker.file_size == 0 {
            row.push(Ink::Shade, "     —");
        } else {
            row.push(Ink::Text, format!("  {percent:>3}%"));
        }
        if show_speed {
            let value = if worker.verifying {
                "verifying".to_owned()
            } else if percent == 100 {
                "finishing".to_owned()
            } else {
                rate(worker.speed)
            };
            row.align(width, Ink::Shade, &value);
        }
        lines.push(row);
    }
}

fn describe_context(context: Context, active: usize, group: bool) -> String {
    let mut fields = Vec::new();
    if let Some((index, total)) = context.target {
        fields.push(format!("target {index}/{total}"));
    }
    let backend = backend_name(context.backend);
    if !backend.is_empty() {
        fields.push(route_label(backend, context.fallback, usize::MAX));
    }
    if active > 0 && group {
        fields.push(format!("{active} active"));
    }
    fields.join(" · ")
}

pub(super) fn rows(
    data: &ProgressData,
    context: Context,
    theme: &Theme,
    width: usize,
    height: usize,
) -> Vec<Row> {
    let tick = (data.elapsed().as_millis() / 100) as usize;
    let active = context
        .reported
        .map_or_else(|| data.active_worker_count(), |sample| sample.active);
    let parallel = data.parallel_total > 1;
    let group = data.items_total.is_some_and(|total| total > 1) || parallel;
    let backend = backend_name(context.backend);
    let mut description = describe_context(context, active, group);
    if data.scanning && active == 0 && data.current_bytes == 0 {
        let mut row = heading("Scanning", tick);
        let found = if data.files_found == 0 {
            format_eta(data.elapsed().as_secs())
        } else {
            format!("{} found", data.files_found)
        };
        if row.width + 2 + cells(&found) <= width {
            row.push(Ink::Shade, format!("  {found}"));
        }
        if row.width + 2 + cells(&description) <= width {
            row.align(width, Ink::Shade, &description);
        }
        return vec![row];
    }
    let label = data.label().trim_end_matches(" (serve)");
    if data.finalizing() || context.reported.is_some_and(|sample| sample.finalizing) {
        let mut first = heading("Finalizing", tick);
        let bytes = compact_bytes(data.current_bytes);
        if first.width + 2 + cells(&bytes) <= width {
            first.align(width, Ink::Text, &bytes);
        }
        let mut lines = vec![first];
        if height > 1 {
            let mut status = Row::default();
            status.spaces(4);
            let phase = if data.is_verifying() {
                "Verifying BLAKE3"
            } else if data.verify_mode
                && data
                    .items_total
                    .is_some_and(|total| data.items_processed < total)
            {
                if 6 + cells("Awaiting BLAKE3 result") + cells(backend) <= width {
                    "Awaiting BLAKE3 result"
                } else {
                    "BLAKE3 pending"
                }
            } else {
                "Awaiting completion"
            };
            let detail = if 6 + cells(phase) + cells(&description) <= width {
                &description
            } else {
                backend
            };
            join_line(&mut status, phase, detail, width);
            lines.push(status);
        }
        return lines;
    }

    let mut first = heading(label, tick);
    let percent = data.percent() as usize;
    let speed = if label == "Removing" || (!data.scanning && data.total_bytes == 0) {
        String::new()
    } else {
        rate(data.last_speed)
    };
    let remaining = match context.reported {
        Some(sample) => sample.eta_secs,
        None => data.estimate_eta().map(|value| value.as_secs()),
    };
    let eta = match remaining.filter(|value| *value > 0) {
        Some(seconds) => format!("ETA {}", format_eta(seconds)),
        None if data.scanning => "Scanning".to_owned(),
        None => "ETA —".to_owned(),
    };
    let align_workers = parallel && !speed.is_empty();
    let mut eta_width = cells(&eta).max(9) + 3;
    if align_workers && width >= 70 {
        eta_width = eta_width.max(width.div_ceil(5));
    }
    let rate_column = width.saturating_sub(eta_width);
    let metric_width = eta_width + if speed.is_empty() { 0 } else { RATE_WIDTH };
    let available = width.saturating_sub(first.width + 8);
    let wide = available >= metric_width + 10;
    let bar = if wide {
        available - metric_width
    } else {
        available
    };
    if data.scanning {
        let found = format!("  {} found", data.files_found);
        if first.width + cells(&found) <= width.saturating_sub(if wide { metric_width } else { 0 })
        {
            first.push(Ink::Shade, found);
        }
    } else {
        if bar >= 4 {
            first.spaces(2);
            theme.bar(&mut first, bar, percent, false);
        }
        first.push(Ink::Accent, format!("  {percent:>3}%"));
    }
    if wide {
        if !speed.is_empty() {
            first.align(rate_column, Ink::Text, &speed);
        }
        first.align(width, Ink::Shade, &eta);
    }
    let mut lines = vec![first];
    if lines.len() >= height {
        return lines;
    }

    let short_active = format!("{active} active");
    let amount = if data.scanning {
        compact_bytes(data.current_bytes)
    } else {
        amount(data)
    };
    if !wide {
        let mut rates = Row::default();
        let show_amount = speed.is_empty();
        let mut left = if show_amount { amount.clone() } else { speed };
        if group
            && active > 0
            && !backend.is_empty()
            && 6 + cells(&amount) + cells(&description) > width
            && cells(&left) + 3 + cells(&short_active) + 2 + cells(&eta) + 4 <= width
        {
            left.push_str(" · ");
            left.push_str(&short_active);
            description = describe_context(context, active, false);
        }
        let indent = width.saturating_sub(cells(&left) + cells(&eta) + 2).min(4);
        rates.spaces(indent);
        join_line(&mut rates, &left, &eta, width);
        lines.push(rates);
        if lines.len() == height || (show_amount && !group) {
            return lines;
        }
    }
    let remaining_rows = height.saturating_sub(lines.len() + 1);
    let show_workers = parallel && active > 0 && !data.workers.is_empty() && remaining_rows > 0;
    let mut second = Row::default();
    second.push(Ink::Track, if show_workers { "  │ " } else { "    " });
    second.push(Ink::Text, amount);
    let available = width.saturating_sub(second.width + 2);
    if cells(&description) > available {
        description = route_label(backend, context.fallback, available);
        if (description.is_empty() || backend == "Local")
            && active > remaining_rows.min(MAX_WORKERS)
            && parallel
            && cells(&short_active) <= available
        {
            description = short_active;
        }
    }
    let limit = width.saturating_sub(cells(&description) + 2);
    if group && data.total_bytes > 0 && label != "Removing" {
        if let Some(total) = data.items_total {
            let noun = if data.files_only { "files" } else { "items" };
            let count = format!(" · {} / {total} {noun}", data.items_processed);
            if second.width + cells(&count) <= limit {
                second.push(Ink::Shade, count);
            }
        }
    } else if wide && label != "Removing" && !data.scanning && context.reported.is_none() {
        let elapsed = format!(" · {} elapsed", format_eta(data.elapsed().as_secs()));
        if second.width + cells(&elapsed) + 12 <= limit {
            second.push(Ink::Shade, elapsed);
        }
    }
    let status = if data.is_verifying() {
        " · Verifying BLAKE3"
    } else if context.verify_requested && data.verify_mode {
        " · BLAKE3 pending"
    } else {
        ""
    };
    if !status.is_empty() && second.width + cells(status) <= limit {
        second.push(Ink::Shade, status);
    }
    let room = limit.saturating_sub(second.width + 3);
    if !show_workers && !data.current_file.is_empty() && room >= 8 && (wide || group) {
        second.push(Ink::Track, " · ");
        second.push(Ink::Shade, clip_name(&data.current_file, room));
    }
    if !description.is_empty() {
        second.align(width, Ink::Shade, &description);
    }
    lines.push(second);

    if show_workers {
        let slots = remaining_rows.min(MAX_WORKERS);
        let count = active.min(slots).min(data.workers.len());
        let show_speed = align_workers && wide;
        let detail_width = if show_speed { rate_column } else { width };
        let visible: Vec<_> = data
            .workers
            .iter()
            .filter(|worker| worker.active)
            .take(count)
            .collect();
        append_worker_rows(&mut lines, &visible, detail_width, show_speed, theme);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> (ProgressData, Context<'static>, Theme) {
        let mut data = ProgressData::new(5 * 1024 * 1024);
        data.operation_type = "Copying".into();
        data.items_total = Some(1);
        data.current_bytes = 2 * 1024 * 1024;
        data.last_speed = 0.5;
        data.verify_mode = true;
        let context = Context {
            backend: Some("serve"),
            verify_requested: true,
            ..Context::default()
        };
        (data, context, Theme::new(false))
    }

    fn render(
        data: &ProgressData,
        context: Context,
        theme: &Theme,
        width: usize,
        height: usize,
    ) -> Vec<String> {
        let lines = rows(data, context, theme, width, height);
        assert!(!lines.is_empty() && lines.len() <= height);
        lines
            .into_iter()
            .map(|line| {
                let text = line.paint(theme, width);
                assert!(cells(&text) <= width, "{width}: {text}");
                assert!(!text.chars().any(crate::core::terminal_control));
                text
            })
            .collect()
    }

    #[test]
    fn a_single_file_moves_metrics_to_the_next_row_only_as_needed() {
        let (data, context, theme) = example();
        let wide = render(&data, context, &theme, 97, 10);
        assert_eq!(wide.len(), 2);
        assert!(
            wide[0].contains("40%")
                && wide[0].contains("512 KiB/s")
                && wide[0].ends_with("ETA 00:06")
        );
        assert!(wide[1].contains("2 / 5 MiB") && wide[1].ends_with("SSH (serve)"));
        assert!(wide[1].contains("BLAKE3 pending"));
        let narrow = render(&data, context, &theme, 37, 5);
        assert_eq!(narrow.len(), 3);
        assert!(narrow[0].ends_with("40%"));
        assert!(narrow[1].contains("512 KiB/s") && narrow[1].ends_with("ETA 00:06"));
        assert!(narrow[2].ends_with("SSH (serve)"));
        let short = render(&data, context, &theme, 25, 2);
        assert!(short[1].contains("512 KiB/s") && short[1].contains("ETA"));
    }

    #[test]
    fn parallel_detail_is_bounded_and_rejects_injected_controls() {
        let (mut data, context, theme) = example();
        data.items_total = Some(80);
        data.init_workers(32);
        for index in 0..32 {
            data.update_worker(
                index,
                &format!("相机/00{index}_山间清晨🚃\n\u{202e}\x1b[2J.mov"),
                1024,
                index as u64 * 31,
            );
        }
        for width in 14..=128 {
            for height in 1..=10 {
                let lines = render(&data, context, &theme, width, height);
                assert!(
                    lines
                        .iter()
                        .filter(|line| line.contains('├') || line.contains('└'))
                        .count()
                        <= MAX_WORKERS
                );
            }
        }
        let lines = render(&data, context, &theme, 99, 20);
        assert_eq!(lines.len(), MAX_WORKERS + 2);
        assert!(lines[1].ends_with("32 active"));
        assert!(lines[2].contains("山间清晨"));
        assert!(lines.last().unwrap().starts_with("  └─ "));
        assert!(lines[..2].iter().all(|line| cells(line) == 99));
        assert!(lines[2..].iter().all(|line| cells(line) == 79));
        let percent_column = cells(lines[0].split_once('%').unwrap().0);
        for line in &lines[2..] {
            assert_eq!(cells(line.split_once('%').unwrap().0), percent_column);
        }
    }

    #[test]
    fn compact_details_keep_the_parts_that_distinguish_files() {
        let (mut data, context, theme) = example();
        let names = [
            "footage/001_山间清晨.mov",
            "footage/002_山间清晨.mov",
            "camera-a/shot_045.mov",
            "camera-b/shot_045.mov",
            "footage/风景素材_春_高分辨率.mov",
            "footage/风景素材_秋_高分辨率.mov",
        ];
        data.items_total = Some(names.len());
        data.init_workers(names.len());
        for (index, name) in names.iter().enumerate() {
            data.update_worker(index, name, 1024, 512);
        }
        for width in 25..=110 {
            let lines = render(&data, context, &theme, width, 10);
            let markers = ["001", "002", "a/", "b/", "春", "秋"];
            for (line, marker) in lines[lines.len() - names.len()..].iter().zip(markers) {
                assert!(line.contains(marker), "{width}: {line}");
                assert!(line.contains(".mov"), "{width}: {line}");
            }
        }
    }

    #[test]
    fn parallel_columns_align_and_leave_room_for_the_actual_route() {
        let (mut data, mut context, theme) = example();
        data.items_total = Some(4);
        data.init_workers(4);
        for index in 0..4 {
            data.update_worker(index, &format!("素材/山间清晨{index}.mov"), 1024, 512);
        }
        context.fallback = true;
        for width in 37..=110 {
            let lines = render(&data, context, &theme, width, 6);
            let title = cells(lines[0].split_once('%').unwrap().0);
            for line in lines
                .iter()
                .filter(|line| line.contains('├') || line.contains('└'))
            {
                assert_eq!(cells(line.split_once('%').unwrap().0), title, "{lines:?}");
            }
            let frame = lines.join("\n");
            assert!(frame.contains("SSH (serve)"), "{frame}");
            assert_eq!(frame.matches("4 active").count(), 1, "{frame}");
        }
        let narrow = render(&data, context, &theme, 37, 6);
        assert!(narrow[1].contains("4 active") && narrow[1].ends_with("ETA 00:06"));
        assert!(narrow[2].ends_with("SSH (serve) (fallback)"));
    }

    #[test]
    fn scan_and_finalization_never_promise_success() {
        let (mut data, mut context, theme) = example();
        data.scanning = true;
        data.current_bytes = 0;
        data.files_found = 6;
        let scan = render(&data, context, &theme, 79, 8);
        assert_eq!(scan.len(), 1);
        assert!(scan[0].contains("Scanning") && scan[0].contains("6 found"));
        assert!(!scan[0].contains('%'));
        data.scanning = false;
        data.current_bytes = data.total_bytes;
        context.fallback = true;
        let pending = render(&data, context, &theme, 79, 8);
        assert!(pending[0].contains("Finalizing"));
        assert!(pending[1].contains("Awaiting BLAKE3 result"));
        data.verifying = 1;
        let verifying = render(&data, context, &theme, 79, 8);
        assert!(verifying[1].contains("Verifying BLAKE3"));
        assert!(verifying[1].contains("SSH (serve) (fallback)"));
        assert!(!verifying.join("\n").contains("verified"));
    }
}
