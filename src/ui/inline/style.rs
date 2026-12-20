use crate::ui::utils::{cells, clip_line, get_gradient_color, parse_hex_color, terminal_control};
use crossterm::style::{Attribute, Color, SetAttribute, SetForegroundColor};
use std::fmt::Write;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Copy)]
pub(super) enum Ink {
    Text,
    Title,
    Shade,
    Track,
    Accent,
    Bar(usize),
    Secondary,
    Good,
    Bad,
}

#[derive(Default)]
pub(super) struct Row {
    spans: Vec<(Ink, String)>,
    pub width: usize,
}

impl Row {
    pub fn push(&mut self, ink: Ink, text: impl Into<String>) {
        let text = text.into();
        self.width += cells(&text);
        self.spans.push((ink, text));
    }

    pub fn spaces(&mut self, count: usize) {
        if count > 0 {
            self.push(Ink::Text, " ".repeat(count));
        }
    }

    pub fn align(&mut self, column: usize, ink: Ink, text: &str) {
        self.spaces(column.saturating_sub(self.width + cells(text)));
        self.push(ink, text);
    }

    pub fn paint(&self, theme: &Theme, width: usize) -> String {
        let mut output = String::with_capacity(self.width.min(width));
        let mut foreground = Color::Reset;
        let mut remaining = width;
        for (ink, text) in &self.spans {
            if remaining == 0 {
                break;
            }
            let length = cells(text);
            if length > remaining {
                theme.paint(
                    &mut output,
                    &mut foreground,
                    *ink,
                    &clip_line(text, remaining),
                );
                break;
            }
            theme.paint(&mut output, &mut foreground, *ink, text);
            remaining -= length;
        }
        if foreground != Color::Reset {
            let _ = write!(output, "{}", SetAttribute(Attribute::Reset));
        }
        output
    }
}

pub(super) struct Theme {
    color: bool,
    full: String,
    rest: String,
    palette: [Color; 8],
    gradient: [Color; 5],
}

fn glyph<'a>(value: &'a str, fallback: &'a str) -> &'a str {
    if cells(value) == 1
        && !value.chars().any(terminal_control)
        && value.graphemes(true).count() == 1
    {
        value
    } else {
        fallback
    }
}

fn ansi_cube(red: u8, green: u8, blue: u8) -> Color {
    let channel = |value: u8| match value {
        0..=47 => 0,
        48..=114 => 1,
        value => (value - 35) / 40,
    };
    Color::AnsiValue(16 + channel(red) * 36 + channel(green) * 6 + channel(blue))
}

impl Theme {
    pub fn new(color: bool) -> Self {
        let config = &crate::config::CONFIG.progress.theme;
        let term = std::env::var("TERM").unwrap_or_default();
        let rgb = matches!(
            std::env::var("COLORTERM").as_deref(),
            Ok("truecolor" | "24bit")
        ) || term.contains("direct")
            || term.contains("ghostty");
        let palette = |value: Color, basic: Color| match value {
            Color::Rgb { r, g, b } if !rgb && term.contains("256color") => ansi_cube(r, g, b),
            Color::Rgb { .. } if !rgb => basic,
            _ => value,
        };
        let text = parse_hex_color(&config.text_color);
        let light = crate::config::light_terminal_background();
        let tone = |dark, pale| parse_hex_color(if light { pale } else { dark });
        let accent = if light {
            Color::DarkMagenta
        } else {
            Color::Magenta
        };
        Self {
            color,
            full: glyph(&config.bar_complete_char, "━").to_owned(),
            rest: glyph(&config.bar_incomplete_char, "─").to_owned(),
            palette: [
                palette(text, Color::Reset),
                Color::Reset,
                palette(tone("#9DA8BC", "#525E73"), Color::Reset),
                palette(parse_hex_color(&config.border_color), Color::DarkGrey),
                palette(parse_hex_color(&config.title_color), accent),
                palette(
                    tone("#83DEB9", "#157256"),
                    if light {
                        Color::DarkGreen
                    } else {
                        Color::Green
                    },
                ),
                palette(
                    tone("#FF8F94", "#B52D47"),
                    if light { Color::DarkRed } else { Color::Red },
                ),
                palette(
                    tone("#A59AC8", "#705B99"),
                    if light { Color::DarkBlue } else { Color::Blue },
                ),
            ],
            gradient: std::array::from_fn(|index| {
                palette(
                    get_gradient_color(&config.bar_gradient, index as f32 / 4.0),
                    accent,
                )
            }),
        }
    }

    fn paint(&self, output: &mut String, foreground: &mut Color, ink: Ink, text: &str) {
        if !self.color || text.trim().is_empty() {
            output.push_str(text);
            return;
        }
        let color = match ink {
            Ink::Text => self.palette[0],
            Ink::Title => self.palette[1],
            Ink::Shade => self.palette[2],
            Ink::Track => self.palette[3],
            Ink::Accent => self.palette[4],
            Ink::Good => self.palette[5],
            Ink::Bad => self.palette[6],
            Ink::Secondary => self.palette[7],
            Ink::Bar(index) => self.gradient[index],
        };
        let bold = matches!(ink, Ink::Title | Ink::Good | Ink::Bad);
        if *foreground != color {
            let _ = write!(output, "{}", SetForegroundColor(color));
            *foreground = color;
        }
        if bold {
            let _ = write!(output, "{}", SetAttribute(Attribute::Bold));
        }
        output.push_str(text);
        if bold {
            let _ = write!(output, "{}", SetAttribute(Attribute::Reset));
            *foreground = Color::Reset;
        }
    }

    pub fn bar(&self, row: &mut Row, width: usize, percent: usize, secondary: bool) {
        let done = (width * percent.min(100) / 100).max(usize::from(percent > 0 && width > 0));
        if secondary {
            row.push(Ink::Secondary, self.full.repeat(done));
        } else {
            let bands = if self.color {
                done.min(self.gradient.len())
            } else {
                1
            };
            for index in 0..bands {
                let count = done * (index + 1) / bands - done * index / bands;
                row.push(Ink::Bar(index), self.full.repeat(count));
            }
        }
        row.push(Ink::Track, self.rest.repeat(width - done));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjacent_colors_are_coalesced_and_never_leak_to_the_next_line() {
        let mut theme = Theme::new(true);
        theme.palette[2] = Color::Blue;
        theme.palette[3] = Color::DarkGrey;
        let mut row = Row::default();
        row.push(Ink::Shade, "one");
        row.spaces(1);
        row.push(Ink::Shade, "two");
        row.push(Ink::Track, "!");
        let blue = SetForegroundColor(Color::Blue);
        let grey = SetForegroundColor(Color::DarkGrey);
        let reset = SetAttribute(Attribute::Reset);
        assert_eq!(row.paint(&theme, 8), format!("{blue}one two{grey}!{reset}"));
        assert_eq!(row.paint(&theme, 3), format!("{blue}one{reset}"));
        theme.color = false;
        assert_eq!(row.paint(&theme, 8), "one two!");
    }

    #[test]
    fn custom_bar_glyphs_are_one_safe_terminal_cell() {
        for text in ["\x1b[2J", "ab", "🌱", "\n", "中", ""] {
            assert_eq!(glyph(text, "─"), "─");
        }
        assert_eq!(glyph("═", "─"), "═");
    }
}
