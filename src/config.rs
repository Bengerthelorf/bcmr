use config::{Config as ConfigLoader, ConfigError, File, FileFormat};
use directories::ProjectDirs;
use once_cell::sync::{Lazy, OnceCell};
use serde::Deserialize;
use std::sync::atomic::{AtomicBool, Ordering};

static JSON_MODE: AtomicBool = AtomicBool::new(false);
static JSON_TERMINAL_EMITTED: AtomicBool = AtomicBool::new(false);

pub fn set_json_mode(enabled: bool) {
    JSON_MODE.store(enabled, Ordering::Relaxed);
    JSON_TERMINAL_EMITTED.store(false, Ordering::Relaxed);
}

pub fn is_json_mode() -> bool {
    JSON_MODE.load(Ordering::Relaxed)
}

pub fn mark_json_terminal_emitted() {
    JSON_TERMINAL_EMITTED.store(true, Ordering::Release);
}

pub fn json_terminal_emitted() -> bool {
    JSON_TERMINAL_EMITTED.load(Ordering::Acquire)
}

use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize, Clone)]
pub struct Config {
    pub progress: ProgressConfig,
    #[serde(default)]
    pub copy: CopyConfig,
    #[serde(default)]
    pub scp: ScpConfig,
    #[serde(default)]
    pub transfer: TransferConfig,
    #[serde(default)]
    pub update_check: UpdateCheck,
    #[serde(default)]
    pub paths: std::collections::HashMap<String, String>,
    #[serde(default)]
    pub host: std::collections::HashMap<String, HostDefaults>,
    #[serde(default)]
    pub profile: std::collections::HashMap<String, ProfileDefaults>,
}

#[derive(Debug, Deserialize, Clone, Default)]
pub struct HostDefaults {
    #[serde(default)]
    pub default_args: Vec<String>,
}

#[derive(Debug, Deserialize, Clone, Default)]
pub struct ProfileDefaults {
    #[serde(default)]
    pub default_args: Vec<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct TransferConfig {
    #[serde(default = "default_fallback_warning")]
    pub fallback_warning: bool,
}

fn default_fallback_warning() -> bool {
    true
}

impl Default for TransferConfig {
    fn default() -> Self {
        Self {
            fallback_warning: default_fallback_warning(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateCheck {
    Notify,
    Quiet,
    #[default]
    Off,
}

#[derive(Debug, Deserialize, Clone)]
pub struct CopyConfig {
    #[serde(default = "default_reflink")]
    pub reflink: String,
    #[serde(default = "default_sparse")]
    pub sparse: String,
}

impl Default for CopyConfig {
    fn default() -> Self {
        Self {
            reflink: default_reflink(),
            sparse: default_sparse(),
        }
    }
}

pub(crate) fn valid_copy_mode(mode: &str) -> bool {
    matches!(
        mode.to_ascii_lowercase().as_str(),
        "auto" | "force" | "disable" | "never"
    )
}

fn default_reflink() -> String {
    "auto".to_string()
}

fn default_sparse() -> String {
    "auto".to_string()
}

fn default_parallel_transfers() -> usize {
    4
}

#[derive(Debug, Deserialize, Clone)]
pub struct ScpConfig {
    #[serde(default = "default_parallel_transfers")]
    pub parallel_transfers: usize,
    #[serde(default = "default_compression")]
    pub compression: String,
}

impl Default for ScpConfig {
    fn default() -> Self {
        Self {
            parallel_transfers: default_parallel_transfers(),
            compression: default_compression(),
        }
    }
}

fn default_compression() -> String {
    "auto".to_string()
}

#[derive(Debug, Deserialize, Clone)]
pub struct ProgressConfig {
    pub style: String,
    pub theme: ThemeConfig,
    pub layout: LayoutConfig,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ThemeConfig {
    pub bar_complete_char: String,
    pub bar_incomplete_char: String,
    pub bar_gradient: Vec<String>,
    pub text_color: String,
    pub border_color: String,
    pub title_color: String,
}

pub(crate) fn light_terminal_background() -> bool {
    std::env::var("COLORFGBG")
        .is_ok_and(|value| matches!(value.rsplit(';').next(), Some("7" | "15" | "231" | "255")))
}

#[derive(Debug, Deserialize, Clone)]
pub struct LayoutConfig {
    pub box_style: String,
}

impl Default for Config {
    fn default() -> Self {
        let (start, end, border, title) = if light_terminal_background() {
            ("#6042AC", "#8553C7", "#96A0B6", "#6841AE")
        } else {
            ("#A78AF5", "#CDBDFF", "#596078", "#BBA6FF")
        };
        Self {
            progress: ProgressConfig {
                style: "auto".to_string(),
                theme: ThemeConfig {
                    bar_complete_char: "━".to_string(),
                    bar_incomplete_char: "─".to_string(),
                    bar_gradient: vec![start.to_string(), end.to_string()],
                    text_color: "reset".to_string(),
                    border_color: border.to_string(),
                    title_color: title.to_string(),
                },
                layout: LayoutConfig {
                    box_style: "rounded".to_string(),
                },
            },
            copy: CopyConfig::default(),
            scp: ScpConfig::default(),
            transfer: TransferConfig::default(),
            update_check: UpdateCheck::default(),
            paths: std::collections::HashMap::new(),
            host: std::collections::HashMap::new(),
            profile: std::collections::HashMap::new(),
        }
    }
}

static EXPLICIT_CONFIG: OnceCell<(PathBuf, ConfigLoader)> = OnceCell::new();

pub(crate) fn select_explicit_config(path: &str) -> Result<(), String> {
    let file = Path::new(path);
    if matches!(file.try_exists(), Ok(false)) {
        return Err(format!("--config file not found: {path}"));
    }
    let layer = load_layer(file).map_err(|error| format!("--config is not valid: {error}"))?;
    EXPLICIT_CONFIG
        .set((file.to_owned(), layer))
        .map_err(|_| "--config cannot be supplied more than once".to_string())
}

fn load_layer(path: &Path) -> Result<ConfigLoader, ConfigError> {
    use std::io::Read;
    const LIMIT: u64 = 4 * 1024 * 1024;
    let invalid = |message: &str| ConfigError::Message(format!("{}: {message}", path.display()));
    let format = match path.extension().and_then(|ext| ext.to_str()) {
        Some("yaml" | "yml") => FileFormat::Yaml,
        Some("toml") => FileFormat::Toml,
        _ => {
            return Err(invalid(
                "expected a .toml, .yaml or .yml configuration file",
            ))
        }
    };
    let read_error = |error: std::io::Error| invalid(&error.to_string());
    if !path.metadata().map_err(read_error)?.is_file() {
        return Err(invalid("configuration must be a regular file"));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = options.open(path).map_err(read_error)?;
    let metadata = file.metadata().map_err(read_error)?;
    if !metadata.is_file() {
        return Err(invalid("configuration must be a regular file"));
    }
    let mut text = String::new();
    if metadata.len() > LIMIT
        || file
            .take(LIMIT + 1)
            .read_to_string(&mut text)
            .map_err(read_error)? as u64
            > LIMIT
    {
        return Err(invalid("configuration exceeds 4 MiB"));
    }
    let contents = text.strip_prefix('\u{feff}').unwrap_or(&text);
    ConfigLoader::builder()
        .add_source(File::from_str(contents, format))
        .build()
        .map_err(|error| {
            let message = error.to_string();
            let location = |key: &str| {
                message
                    .split_once(key)
                    .and_then(|(_, rest)| rest.split(|ch: char| !ch.is_ascii_digit()).next())
                    .and_then(|digits| digits.parse::<usize>().ok())
            };
            match (location("line "), location("column ")) {
                (Some(line), Some(column)) => invalid(&format!(
                    "configuration syntax error at line {line}, column {column}"
                )),
                (Some(line), _) => invalid(&format!("configuration syntax error at line {line}")),
                _ => invalid("configuration syntax error"),
            }
        })
}

pub static CONFIG: Lazy<Config> = Lazy::new(|| {
    Config::new().unwrap_or_else(|e| {
        if is_json_mode() {
            let _ = crate::ui::json::emit_terminal_error(
                "bcmr", &format!("failed to parse configuration: {e}"), "invalid_input");
            std::process::exit(2);
        }
        eprintln!("bcmr: failed to parse configuration: {}", crate::ui::utils::terminal_text(&e.to_string()));
        eprintln!("bcmr: run `bcmr doctor` to inspect active configuration files, or select one with --config <PATH>");
        std::process::exit(2);
    })
});

pub fn parse_alias_token(input: &str) -> Option<(&str, &str)> {
    let bytes = input.as_bytes();
    if bytes.first() != Some(&b'@') {
        return None;
    }
    let (name_end, suffix_start) = match input[1..].find('/') {
        Some(rel) => (1 + rel, 1 + rel),
        None => (input.len(), input.len()),
    };
    let name = &input[1..name_end];
    if name.is_empty() {
        return None;
    }
    Some((name, &input[suffix_start..]))
}

pub fn is_valid_alias_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub fn resolve_path_alias(
    input: &str,
    paths: &std::collections::HashMap<String, String>,
) -> Option<String> {
    let (name, suffix) = parse_alias_token(input)?;
    let target = paths.get(name)?;
    if suffix.is_empty() {
        Some(target.clone())
    } else {
        Some(format!("{}{}", target.trim_end_matches('/'), suffix))
    }
}

/// Existing file layers, in the same order used by normal commands.
pub fn config_sources() -> Vec<PathBuf> {
    let mut sources = Vec::new();
    let user_config_dir =
        directories::UserDirs::new().map(|u| u.home_dir().join(".config").join("bcmr"));
    let mut config_dirs = Vec::new();
    if let Some(dir) = user_config_dir {
        config_dirs.push(dir);
    }
    if let Some(proj_dirs) = ProjectDirs::from("com", "bcmr", "bcmr") {
        let dir = proj_dirs.config_dir().to_path_buf();
        if !config_dirs.contains(&dir) {
            config_dirs.push(dir);
        }
    }
    for dir in config_dirs {
        for filename in ["config.toml", "config.yaml"] {
            let path = dir.join(filename);
            if path.try_exists().unwrap_or(true) {
                sources.push(path);
            }
        }
    }
    if let Some((path, _)) = EXPLICIT_CONFIG.get() {
        sources.push(path.clone());
    } else if let Some(override_path) = std::env::var_os("BCMR_CONFIG") {
        let path = PathBuf::from(override_path);
        if path.try_exists().unwrap_or(true) {
            sources.push(path);
        }
    }
    sources
}

impl Config {
    pub fn new() -> Result<Self, ConfigError> {
        Self::from_sources(&config_sources())
    }

    pub fn from_sources(sources: &[PathBuf]) -> Result<Self, ConfigError> {
        let mut s = ConfigLoader::builder();

        let defaults = Config::default();

        s = s
            .set_default("progress.style", defaults.progress.style)
            .unwrap()
            .set_default(
                "progress.theme.bar_complete_char",
                defaults.progress.theme.bar_complete_char,
            )
            .unwrap()
            .set_default(
                "progress.theme.bar_incomplete_char",
                defaults.progress.theme.bar_incomplete_char,
            )
            .unwrap()
            .set_default(
                "progress.theme.bar_gradient",
                defaults.progress.theme.bar_gradient,
            )
            .unwrap()
            .set_default(
                "progress.theme.text_color",
                defaults.progress.theme.text_color,
            )
            .unwrap()
            .set_default(
                "progress.theme.border_color",
                defaults.progress.theme.border_color,
            )
            .unwrap()
            .set_default(
                "progress.theme.title_color",
                defaults.progress.theme.title_color,
            )
            .unwrap()
            .set_default(
                "progress.layout.box_style",
                defaults.progress.layout.box_style,
            )
            .unwrap()
            .set_default("copy.reflink", defaults.copy.reflink)
            .unwrap()
            .set_default("copy.sparse", defaults.copy.sparse)
            .unwrap()
            .set_default(
                "scp.parallel_transfers",
                defaults.scp.parallel_transfers as i64,
            )
            .unwrap()
            .set_default("scp.compression", defaults.scp.compression)
            .unwrap()
            .set_default(
                "transfer.fallback_warning",
                defaults.transfer.fallback_warning,
            )
            .unwrap()
            .set_default("update_check", "off")
            .unwrap();

        for path in sources {
            let layer = match EXPLICIT_CONFIG.get() {
                Some((selected, layer)) if selected == path => layer.clone(),
                _ => load_layer(path)?,
            };
            s = s.add_source(layer);
        }

        let config: Self = s.build()?.try_deserialize()?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if !matches!(
            self.progress.style.to_ascii_lowercase().as_str(),
            "auto" | "tui" | "inline" | "plain" | "off" | "fancy"
        ) {
            return Err(ConfigError::Message(format!(
                "progress.style must be one of auto, tui, inline, plain, or off (got {:?})",
                self.progress.style
            )));
        }
        for (key, mode) in [
            ("copy.reflink", &self.copy.reflink),
            ("copy.sparse", &self.copy.sparse),
        ] {
            if !valid_copy_mode(mode) {
                return Err(ConfigError::Message(format!(
                    "{key} must be one of auto, force, disable, or never (got {mode:?})"
                )));
            }
        }
        if !matches!(
            self.scp.compression.to_ascii_lowercase().as_str(),
            "auto" | "force" | "off" | "never"
        ) {
            return Err(ConfigError::Message(format!(
                "scp.compression must be one of auto, force, off, or never (got {:?})",
                self.scp.compression
            )));
        }
        if self.scp.parallel_transfers > crate::core::MAX_PARALLELISM {
            return Err(ConfigError::Message(format!(
                "scp.parallel_transfers cannot exceed {}",
                crate::core::MAX_PARALLELISM
            )));
        }
        if self.scp.parallel_transfers == 0 {
            return Err(ConfigError::Message(
                "scp.parallel_transfers must be greater than zero".to_string(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let cfg = Config::default();
        assert_eq!(cfg.progress.style, "auto");
        assert_eq!(cfg.update_check, UpdateCheck::Off);
    }

    #[test]
    fn progress_style_rejects_unknown_values() {
        let mut cfg = Config::default();
        cfg.progress.style = "fancyy".to_string();
        let error = cfg.validate().unwrap_err().to_string();
        assert!(error.contains("progress.style must be one of"), "{error}");
    }

    #[test]
    fn test_default_theme() {
        let cfg = Config::default();
        assert_eq!(cfg.progress.theme.bar_gradient.len(), 2);
        assert_eq!(cfg.progress.layout.box_style, "rounded");
    }

    #[test]
    fn test_config_new_loads_defaults() {
        let cfg = Config::new().unwrap();
        assert!(!cfg.progress.style.is_empty());
    }

    #[test]
    fn test_config_validation_rejects_zero_parallel_transfers() {
        let mut config = Config::default();
        config.scp.parallel_transfers = 0;

        assert!(
            config.validate().is_err(),
            "zero configured parallel transfers must fail validation"
        );
    }

    #[test]
    fn test_static_config() {
        assert!(!CONFIG.progress.style.is_empty());
    }

    #[test]
    fn test_resolve_path_alias_returns_none_for_non_alias() {
        let mut paths = std::collections::HashMap::new();
        paths.insert("proj".to_string(), "host:/data".to_string());
        assert!(resolve_path_alias("file.bin", &paths).is_none());
        assert!(resolve_path_alias("host:/x", &paths).is_none());
        assert!(resolve_path_alias("@", &paths).is_none()); // empty name
    }

    #[test]
    fn test_resolve_path_alias_preserves_trailing_slash_for_bare_alias() {
        let mut paths = std::collections::HashMap::new();
        paths.insert("proj".to_string(), "host:/data/".to_string());
        assert_eq!(resolve_path_alias("@proj", &paths).unwrap(), "host:/data/");
        paths.insert("flat".to_string(), "host:/var".to_string());
        assert_eq!(resolve_path_alias("@flat", &paths).unwrap(), "host:/var");
    }

    #[test]
    fn test_is_valid_alias_name() {
        assert!(is_valid_alias_name("proj"));
        assert!(is_valid_alias_name("Proj_2"));
        assert!(is_valid_alias_name("a-b-c"));
        assert!(is_valid_alias_name("_underscore"));
        assert!(!is_valid_alias_name(""));
        assert!(!is_valid_alias_name("1leading-digit"));
        assert!(!is_valid_alias_name("with space"));
        assert!(!is_valid_alias_name("with/slash"));
        assert!(!is_valid_alias_name("with:colon"));
    }

    #[test]
    fn test_parse_alias_token() {
        assert_eq!(parse_alias_token("@proj"), Some(("proj", "")));
        assert_eq!(parse_alias_token("@proj/x/y"), Some(("proj", "/x/y")));
        assert_eq!(parse_alias_token("local"), None);
        assert_eq!(parse_alias_token("@"), None);
    }

    #[test]
    fn test_resolve_path_alias_appends_suffix() {
        let mut paths = std::collections::HashMap::new();
        paths.insert("proj".to_string(), "host:/data/".to_string());
        assert_eq!(
            resolve_path_alias("@proj/sub/file.bin", &paths).unwrap(),
            "host:/data/sub/file.bin"
        );
        paths.insert("dst".to_string(), "host:/var".to_string());
        assert_eq!(
            resolve_path_alias("@dst/log", &paths).unwrap(),
            "host:/var/log"
        );
    }

    #[test]
    fn test_resolve_path_alias_unknown_returns_none() {
        let paths = std::collections::HashMap::new();
        assert!(resolve_path_alias("@unknown/file", &paths).is_none());
    }
}
