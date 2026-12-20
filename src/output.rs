use serde::Serialize;
use std::path::PathBuf;

#[derive(Serialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum CommandOutput {
    Check(CheckResult),
    Error(ErrorResult),
}

#[derive(Serialize)]
pub struct CheckResult {
    pub schema_version: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comparison: Option<&'static str>,
    pub status: Status,
    pub in_sync: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<FileDiff>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub modified: Vec<FileDiff>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<FileDiff>,
    pub summary: CheckSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
}

fn serialize_diff_path<S: serde::Serializer>(
    path: &std::path::Path,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap;
    let mut map = serializer.serialize_map(None)?;
    map.serialize_entry("path", &path.to_string_lossy())?;
    if let Some(raw) = crate::ui::json::path_bytes_hex(path) {
        map.serialize_entry("path_bytes_hex", &raw)?;
    }
    map.end()
}

#[derive(Serialize)]
pub struct FileDiff {
    #[serde(flatten, serialize_with = "serialize_diff_path")]
    pub path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub src_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dst_size: Option<u64>,
    pub is_dir: bool,
}

#[derive(Serialize, Default)]
pub struct CheckSummary {
    pub hashed_files: u64,
    pub metadata_matches: u64,
    pub size_only_matches: u64,
    pub added: u64,
    pub modified: u64,
    pub missing: u64,
    pub total_bytes: u64,
}

#[derive(Serialize)]
pub struct ErrorResult {
    pub status: Status,
    pub error: String,
    pub error_kind: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Success,
    Error,
}

impl CheckResult {
    pub fn error(msg: impl Into<String>, kind: impl Into<String>) -> Self {
        Self {
            schema_version: crate::ui::json::SCHEMA_VERSION,
            comparison: None,
            status: Status::Error,
            in_sync: false,
            added: Vec::new(),
            modified: Vec::new(),
            missing: Vec::new(),
            summary: CheckSummary {
                hashed_files: 0,
                metadata_matches: 0,
                size_only_matches: 0,
                added: 0,
                modified: 0,
                missing: 0,
                total_bytes: 0,
            },
            error: Some(msg.into()),
            error_kind: Some(kind.into()),
        }
    }
}

impl CommandOutput {
    pub fn exit_code(&self) -> i32 {
        match self {
            CommandOutput::Check(r) => {
                if matches!(r.status, Status::Error) {
                    2
                } else if r.in_sync {
                    0
                } else {
                    1
                }
            }
            CommandOutput::Error(_) => 2,
        }
    }
}

pub(crate) fn error_kind_from(err: &anyhow::Error) -> String {
    use crate::core::error::BcmrError;
    for cause in err.chain() {
        if let Some(b) = cause.downcast_ref::<BcmrError>() {
            match b {
                BcmrError::SourceNotFound(_) => return "source_not_found".into(),
                BcmrError::SourceChanged(_) => return "source_changed".into(),
                BcmrError::TargetExists(_) => return "already_exists".into(),
                BcmrError::CryptoFailure(_) => return "cryptographic_error".into(),
                BcmrError::SshHostKeyVerificationFailed => {
                    return "host_key_verification_failed".into()
                }
                BcmrError::SshAuthenticationFailed => return "authentication_failed".into(),
                BcmrError::Cancelled => return "cancelled".into(),
                BcmrError::VerificationError(_) => return "verification_failed".into(),
                BcmrError::Io(e) => return io_error_kind(e).into(),
                BcmrError::Config(_) | BcmrError::Regex(_) => return "invalid_input".into(),
                BcmrError::DestinationChanged(_) => return "destination_changed".into(),
                BcmrError::WalkDir(e) if e.io_error().is_some() => {
                    return io_error_kind(e.io_error().unwrap()).into()
                }
                // InvalidInput and the rest carry their detail in the message;
                // fall through to the string heuristics below.
                _ => break,
            }
        }
        if let Some(e) = cause.downcast_ref::<std::io::Error>() {
            return io_error_kind(e).into();
        }
    }
    kind_from_message(&format!("{:#}", err)).into()
}

/// Heuristic categorisation for errors that only exist as formatted text
/// (remote stderr, NDJSON result events, InvalidInput detail).
pub fn kind_from_message(msg: &str) -> &'static str {
    if msg.contains("serve: source changed while being read") {
        "source_changed"
    } else if msg.contains("confirmation required")
        || (msg.contains("non-interactive") && msg.contains("requires"))
    {
        "confirmation_required"
    } else if msg.starts_with("Verification failed for") || msg.contains("hash mismatch") {
        "verification_failed"
    } else if msg.contains("host key verification failed")
        || msg.contains("Host key verification failed")
        || msg.contains("REMOTE HOST IDENTIFICATION HAS CHANGED")
    {
        "host_key_verification_failed"
    } else if msg.contains("SSH authentication failed") {
        "authentication_failed"
    } else if msg.contains("not found") || msg.contains("No such file or directory") {
        "source_not_found"
    } else if msg.contains("already exists") {
        "already_exists"
    } else if msg.contains("Permission denied") || msg.contains("permission denied") {
        "permission_denied"
    } else if msg.contains("cancelled") || msg.contains("Cancelled") || msg == "interrupted" {
        "cancelled"
    } else if msg.contains("Is a directory") || msg.contains("is a directory") {
        "is_directory"
    } else if msg.contains("Verification failed") {
        "verification_failed"
    } else if msg.contains("Invalid input") {
        "invalid_input"
    } else {
        "io_error"
    }
}

fn io_error_kind(e: &std::io::Error) -> &'static str {
    use std::io::ErrorKind;
    match e.kind() {
        ErrorKind::NotFound => "source_not_found",
        ErrorKind::PermissionDenied => "permission_denied",
        ErrorKind::AlreadyExists => "already_exists",
        ErrorKind::Interrupted => "cancelled",
        ErrorKind::InvalidInput | ErrorKind::InvalidData => "invalid_input",
        ErrorKind::IsADirectory => "is_directory",
        _ => "io_error",
    }
}

pub fn print_check_human(r: &CheckResult) {
    use crate::ui::utils::format_bytes;
    use crossterm::style::Color;

    let s = &r.summary;
    if s.metadata_matches > 0 || s.size_only_matches > 0 {
        println!("{} hashed, {} matched by size and time, {} matched by size only. Use --checksum to verify content.",
            s.hashed_files, s.metadata_matches, s.size_only_matches);
    } else if s.hashed_files > 0 {
        println!("BLAKE3 compared {} file pair(s).", s.hashed_files);
    }
    if r.in_sync {
        print_human_line(Color::Green, "In sync.");
        return;
    }

    for d in &r.added {
        print_human_line(
            Color::Green,
            &format!(
                "  + {}{}",
                crate::ui::utils::terminal_path(&d.path),
                if d.is_dir { " (dir)" } else { "" }
            ),
        );
    }
    for d in &r.modified {
        let detail = match (d.src_size, d.dst_size) {
            (Some(s), Some(d)) => {
                format!(
                    " ({} -> {})",
                    format_bytes(s as f64),
                    format_bytes(d as f64)
                )
            }
            (None, Some(_)) => " (source directory, destination file)".into(),
            (Some(_), None) => " (source file, destination directory)".into(),
            _ => String::new(),
        };
        print_human_line(
            Color::Yellow,
            &format!("  ~ {}{}", crate::ui::utils::terminal_path(&d.path), detail),
        );
    }
    for d in &r.missing {
        print_human_line(
            Color::Red,
            &format!(
                "  - {}{}",
                crate::ui::utils::terminal_path(&d.path),
                if d.is_dir { " (dir)" } else { "" }
            ),
        );
    }

    println!(
        "\nSummary: {} added, {} modified, {} missing",
        r.summary.added, r.summary.modified, r.summary.missing
    );
}

fn print_human_line(color: crossterm::style::Color, text: &str) {
    let text = crate::ui::utils::terminal_text(text);
    if crate::ui::progress::color_enabled_for_stdout() {
        use crossterm::style::{ResetColor, SetForegroundColor};
        println!("{}{text}{}", SetForegroundColor(color), ResetColor);
    } else {
        println!("{text}");
    }
}

pub fn error_output(command: &str, err: &anyhow::Error) -> CommandOutput {
    let kind = error_kind_from(err);
    let msg = format!("{:#}", err);
    match command {
        "check" => CommandOutput::Check(CheckResult::error(msg, kind)),
        _ => CommandOutput::Error(ErrorResult {
            status: Status::Error,
            error: msg,
            error_kind: kind,
        }),
    }
}
