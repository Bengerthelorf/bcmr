use crossterm::style::Color;
use std::borrow::Cow;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub(super) use crate::core::terminal_control;

/// Only for human-visible text. Preserve the original bytes for operations
/// and the original string for JSON, which has its own escaping rules.
pub fn terminal_text(text: &str) -> Cow<'_, str> {
    if !text.chars().any(terminal_control) {
        return Cow::Borrowed(text);
    }
    let mut safe = String::with_capacity(text.len());
    for c in text.chars() {
        if terminal_control(c) {
            safe.extend(c.escape_default());
        } else {
            safe.push(c);
        }
    }
    Cow::Owned(safe)
}

pub fn terminal_path(path: &std::path::Path) -> Cow<'_, str> {
    match path.to_string_lossy() {
        Cow::Borrowed(text) => terminal_text(text),
        Cow::Owned(_) => Cow::Owned(terminal_text(&format!("{:?}", path.as_os_str())).into_owned()),
    }
}

pub fn cells(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

fn take_cells(text: &str, budget: usize, from_end: bool) -> &str {
    let mut left = budget;
    let mut selected = 0;
    let mut clusters = text.graphemes(true);
    while let Some(cluster) = if from_end {
        clusters.next_back()
    } else {
        clusters.next()
    } {
        let width = cells(cluster);
        if width > left {
            break;
        }
        left -= width;
        selected += cluster.len();
    }
    if from_end {
        &text[text.len() - selected..]
    } else {
        &text[..selected]
    }
}

/// Fit text by terminal columns, retaining whole grapheme clusters.
pub fn clip_line(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let safe = terminal_text(text);
    if cells(&safe) <= width {
        return safe.into_owned();
    }
    format!("{}…", take_cells(&safe, width - 1, false))
}

/// Preserve the basename suffix and extension on a narrow terminal.
pub fn clip_name(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let safe = terminal_text(text);
    if cells(&safe) <= width {
        return safe.into_owned();
    }
    let suffix = take_cells(&safe, width / 2, true);
    let prefix = take_cells(&safe, width - 1 - cells(suffix), false);
    format!("{prefix}…{suffix}")
}

pub fn format_elapsed(duration: std::time::Duration) -> String {
    match duration.as_millis() {
        0 => "<1 ms".to_string(),
        ms @ 1..=999 => format!("{ms} ms"),
        1000..=9999 => format!("{:.2}s", duration.as_secs_f64()),
        10000..=59999 => format!("{:.1}s", duration.as_secs_f64()),
        _ => format_eta(duration.as_secs()),
    }
}

pub fn compact_bytes(bytes: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let mut unit = 0;
    let mut amount = bytes as f64;
    while amount >= 1024.0 && unit + 1 < UNITS.len() {
        unit += 1;
        amount /= 1024.0;
    }
    if unit == 0 || amount >= 100.0 || amount.fract() == 0.0 {
        format!("{amount:.0} {}", UNITS[unit])
    } else {
        format!("{amount:.1} {}", UNITS[unit])
    }
}

pub fn format_bytes(bytes: f64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;

    if bytes < KB {
        format!("{:.0} B", bytes)
    } else if bytes < MB {
        format!("{:.2} KiB", bytes / KB)
    } else if bytes < GB {
        format!("{:.2} MiB", bytes / MB)
    } else if bytes < TB {
        format!("{:.2} GiB", bytes / GB)
    } else {
        format!("{:.2} TiB", bytes / TB)
    }
}

pub fn format_eta(seconds: u64) -> String {
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let secs = seconds % 60;
    if hours > 0 {
        format!("{:02}:{:02}:{:02}", hours, minutes, secs)
    } else {
        format!("{:02}:{:02}", minutes, secs)
    }
}

pub fn parse_hex_color(hex: &str) -> Color {
    if hex.starts_with('#')
        && hex.len() == 7
        && hex.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit)
    {
        let r = u8::from_str_radix(&hex[1..3], 16).unwrap_or(255);
        let g = u8::from_str_radix(&hex[3..5], 16).unwrap_or(255);
        let b = u8::from_str_radix(&hex[5..7], 16).unwrap_or(255);
        Color::Rgb { r, g, b }
    } else {
        match hex.to_lowercase().as_str() {
            "black" => Color::Black,
            "red" => Color::Red,
            "green" => Color::Green,
            "yellow" => Color::Yellow,
            "blue" => Color::Blue,
            "magenta" => Color::Magenta,
            "cyan" => Color::Cyan,
            "white" => Color::White,
            "reset" => Color::Reset,
            _ => Color::White,
        }
    }
}

pub fn interpolate_color(c1: Color, c2: Color, t: f32) -> Color {
    match (c1, c2) {
        (
            Color::Rgb {
                r: r1,
                g: g1,
                b: b1,
            },
            Color::Rgb {
                r: r2,
                g: g2,
                b: b2,
            },
        ) => {
            let r = (r1 as f32 + (r2 as f32 - r1 as f32) * t) as u8;
            let g = (g1 as f32 + (g2 as f32 - g1 as f32) * t) as u8;
            let b = (b1 as f32 + (b2 as f32 - b1 as f32) * t) as u8;
            Color::Rgb { r, g, b }
        }
        _ => c1,
    }
}

pub fn get_gradient_color(colors: &[String], progress: f32) -> Color {
    if colors.is_empty() {
        return Color::White;
    }
    if colors.len() == 1 {
        return parse_hex_color(&colors[0]);
    }

    let segments = colors.len() - 1;
    let segment_len = 1.0 / segments as f32;

    let segment_idx = (progress / segment_len).floor() as usize;
    let segment_idx = segment_idx.min(segments - 1);

    let t = (progress - (segment_idx as f32 * segment_len)) / segment_len;

    let c1 = parse_hex_color(&colors[segment_idx]);
    let c2 = parse_hex_color(&colors[segment_idx + 1]);

    interpolate_color(c1, c2, t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_labels_are_single_line_and_unicode_cell_bounded() {
        for text in [
            "文档📁/数据.csv",
            "e\u{301}cho👨‍👩‍👧‍👦.txt",
            "a\n\r\x1b[2J\u{202e}txt",
        ] {
            for width in 0..22 {
                for display in [clip_line(text, width), clip_name(text, width)] {
                    assert!(!display.chars().any(terminal_control), "{display:?}");
                    assert!(cells(&display) <= width, "{display:?} > {width}");
                }
            }
        }
        assert_eq!(clip_line("e\u{301}xx", 2), "e\u{301}…");
        assert!(clip_name("原始测量数据.csv", 10).ends_with(".csv"));
        assert_eq!(parse_hex_color("#中文"), Color::White);
    }

    #[test]
    fn durations_do_not_round_short_operations_to_zero() {
        use std::time::Duration;
        assert_eq!(format_elapsed(Duration::from_micros(10)), "<1 ms");
        assert_eq!(format_elapsed(Duration::from_millis(88)), "88 ms");
        assert_eq!(format_elapsed(Duration::from_secs(75)), "01:15");
    }

    #[test]
    fn test_format_bytes_zero() {
        assert_eq!(format_bytes(0.0), "0 B");
    }

    #[test]
    fn test_format_bytes_bytes() {
        assert_eq!(format_bytes(512.0), "512 B");
    }

    #[test]
    fn test_format_bytes_kib() {
        assert_eq!(format_bytes(2048.0), "2.00 KiB");
    }

    #[test]
    fn test_format_bytes_mib() {
        assert_eq!(format_bytes(5.0 * 1024.0 * 1024.0), "5.00 MiB");
    }

    #[test]
    fn test_format_bytes_gib() {
        assert_eq!(format_bytes(2.5 * 1024.0 * 1024.0 * 1024.0), "2.50 GiB");
    }

    #[test]
    fn test_format_eta_seconds_only() {
        assert_eq!(format_eta(45), "00:45");
    }

    #[test]
    fn test_format_eta_minutes() {
        assert_eq!(format_eta(125), "02:05");
    }

    #[test]
    fn test_format_eta_hours() {
        assert_eq!(format_eta(3661), "01:01:01");
    }

    #[test]
    fn test_format_eta_zero() {
        assert_eq!(format_eta(0), "00:00");
    }

    #[test]
    fn test_parse_hex_color_valid() {
        match parse_hex_color("#FF0000") {
            Color::Rgb { r, g, b } => {
                assert_eq!(r, 255);
                assert_eq!(g, 0);
                assert_eq!(b, 0);
            }
            _ => panic!("Expected RGB color"),
        }
    }

    #[test]
    fn test_parse_hex_color_named() {
        assert!(matches!(parse_hex_color("red"), Color::Red));
        assert!(matches!(parse_hex_color("green"), Color::Green));
        assert!(matches!(parse_hex_color("reset"), Color::Reset));
    }

    #[test]
    fn test_parse_hex_color_unknown() {
        assert!(matches!(parse_hex_color("invalid"), Color::White));
    }

    #[test]
    fn test_get_gradient_color_empty() {
        assert!(matches!(get_gradient_color(&[], 0.5), Color::White));
    }

    #[test]
    fn test_get_gradient_color_single() {
        let colors = vec!["#FF0000".to_string()];
        match get_gradient_color(&colors, 0.5) {
            Color::Rgb { r, g, b } => {
                assert_eq!(r, 255);
                assert_eq!(g, 0);
                assert_eq!(b, 0);
            }
            _ => panic!("Expected RGB color"),
        }
    }

    #[test]
    fn test_get_gradient_color_two_colors_midpoint() {
        let colors = vec!["#000000".to_string(), "#FFFFFF".to_string()];
        match get_gradient_color(&colors, 0.5) {
            Color::Rgb { r, g, b } => {
                assert!(r > 100 && r < 200);
                assert_eq!(r, g);
                assert_eq!(g, b);
            }
            _ => panic!("Expected RGB color"),
        }
    }
}
