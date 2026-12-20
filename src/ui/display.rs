use crossterm::style::{Color, ResetColor, SetForegroundColor};
use std::fmt;

pub enum ActionType {
    Remove,
    Add,
    Overwrite,
    Append,
    Move,
    Skip,
}

impl fmt::Display for ActionType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ActionType::Remove => write!(f, "REMOVE"),
            ActionType::Add => write!(f, "ADD"),
            ActionType::Overwrite => write!(f, "OVERWRITE"),
            ActionType::Append => write!(f, "APPEND"),
            ActionType::Move => write!(f, "MOVE"),
            ActionType::Skip => write!(f, "SKIP"),
        }
    }
}

pub fn print_dry_run(action: ActionType, path: &str, details: Option<&str>) -> std::io::Result<()> {
    if crate::config::is_json_mode() {
        return super::json::emit_path_plan(
            &action.to_string().to_ascii_lowercase(),
            std::path::Path::new(path),
            details.map(std::path::Path::new),
            "path",
            None,
        );
    }
    let label = action.to_string();
    let color = match action {
        ActionType::Remove => Color::Red,
        ActionType::Add => Color::Green,
        ActionType::Overwrite => Color::Yellow,
        ActionType::Append => Color::Blue,
        ActionType::Move => Color::Cyan,
        ActionType::Skip => Color::DarkGrey,
    };

    if super::operation::styled_preview() {
        print!("{}", SetForegroundColor(color));
        print!("{label:<10} ");
        print!("{}", ResetColor);
    } else {
        print!("{label:<10} ");
    }

    print!("{}", super::utils::terminal_text(path));

    if let Some(detail) = details {
        print!(" -> {}", super::utils::terminal_text(detail));
    }

    println!();
    Ok(())
}
