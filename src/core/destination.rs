use crate::core::error::BcmrError;
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

fn validate_remote_relative(relative: &str, windows: bool) -> Result<(), BcmrError> {
    for component in relative.split('/') {
        let invalid = component.is_empty()
            || component.contains('\0')
            || matches!(component, "." | "..")
            || (windows
                && component
                    .chars()
                    .any(|c| c < ' ' || r#"<>"|?*"#.contains(c)))
            || (windows && (component.contains(['\\', ':']) || component.ends_with(['.', ' '])));
        let reserved = if windows {
            let stem = component
                .split('.')
                .next()
                .unwrap_or("")
                .trim_end_matches(' ')
                .to_ascii_uppercase();
            matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            ) || stem
                .strip_prefix("COM")
                .or_else(|| stem.strip_prefix("LPT"))
                .is_some_and(|n| {
                    matches!(
                        n,
                        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    )
                })
        } else {
            false
        };
        if invalid || reserved {
            return Err(BcmrError::InvalidInput(format!(
                "Remote filename '{relative}' cannot be represented safely as a local relative path"
            )));
        }
    }
    Ok(())
}

/// Preflight name comparisons for one destination. Never use these keys to
/// open files. Preserve the user's actual spelling for all filesystem I/O.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameRules {
    Exact,
    #[cfg(any(target_os = "macos", test))]
    Canonical,
    Folded,
}

impl NameRules {
    /// SSH/SFTP do not expose a portable name-equivalence query. Refuse
    /// ambiguous overwrites before the first writer on an unknown volume.
    pub fn remote(can_replace: bool) -> Self {
        if can_replace {
            Self::Folded
        } else {
            Self::Exact
        }
    }

    pub fn local(destination: &Path) -> Self {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            // Walk up from a missing destination without creating a probe file.
            let parent = destination
                .ancestors()
                .find(|path| path.is_dir())
                .unwrap_or_else(|| Path::new("."));
            volume_rules(parent)
        }
        #[cfg(windows)]
        {
            let _ = destination;
            Self::Folded
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        {
            let _ = destination;
            Self::Exact
        }
    }

    pub fn key(self, name: &str) -> Cow<'_, str> {
        match self {
            Self::Exact => Cow::Borrowed(name),
            #[cfg(any(target_os = "macos", test))]
            Self::Canonical if name.is_ascii() => Cow::Borrowed(name),
            #[cfg(any(target_os = "macos", test))]
            Self::Canonical => Cow::Owned(name.nfd().collect()),
            Self::Folded if name.is_ascii() => {
                if name.bytes().any(|byte| byte.is_ascii_uppercase()) {
                    Cow::Owned(name.to_ascii_lowercase())
                } else {
                    Cow::Borrowed(name)
                }
            }
            // Canonically equivalent spellings and common multi-character
            // folds (including sharp s and Greek final sigma) can alias.
            Self::Folded => Cow::Owned(
                name.nfd()
                    .flat_map(char::to_uppercase)
                    .flat_map(char::to_lowercase)
                    .nfd()
                    .collect(),
            ),
        }
    }

    pub(crate) fn path_key(self, path: &Path) -> Cow<'_, Path> {
        if let Some(name) = path.to_str() {
            if let Cow::Owned(key) = self.key(name) {
                return Cow::Owned(PathBuf::from(key));
            }
        }
        Cow::Borrowed(path)
    }
}

#[cfg(target_os = "macos")]
fn volume_rules(parent: &Path) -> NameRules {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(parent.as_os_str().as_bytes()) else {
        return NameRules::Folded;
    };
    // SAFETY: path lives throughout this call and is NUL-terminated.
    // APFS normalizes names even on its case-sensitive variant.
    if unsafe { libc::pathconf(path.as_ptr(), libc::_PC_CASE_SENSITIVE) } == 1 {
        NameRules::Canonical
    } else {
        NameRules::Folded
    }
}

#[cfg(target_os = "linux")]
fn volume_rules(parent: &Path) -> NameRules {
    use linux_raw_sys::general::{
        CIFS_SUPER_MAGIC, EXFAT_SUPER_MAGIC, FS_CASEFOLD_FL, MSDOS_SUPER_MAGIC, SMB2_SUPER_MAGIC,
    };
    use rustix::fs::{fstatfs, ioctl_getflags, open, Mode, OFlags};
    let Ok(dir) = open(
        parent,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY,
        Mode::empty(),
    ) else {
        return NameRules::Folded;
    };
    if fstatfs(&dir).is_ok_and(|fs| {
        matches!(
            fs.f_type as u32,
            MSDOS_SUPER_MAGIC | EXFAT_SUPER_MAGIC | CIFS_SUPER_MAGIC | SMB2_SUPER_MAGIC
        )
    }) || ioctl_getflags(&dir).is_ok_and(|flags| flags.bits() & FS_CASEFOLD_FL != 0)
    {
        NameRules::Folded
    } else {
        NameRules::Exact
    }
}

/// Two merged roots can share a container with identical spelling. A file
/// or a differently spelled directory alias must have only one source.
pub fn validate_targets<'a>(
    entries: impl Iterator<Item = (&'a Path, bool)>,
    rules: NameRules,
) -> Result<(), BcmrError> {
    let mut seen = std::collections::HashMap::with_capacity(entries.size_hint().0);
    for (path, is_dir) in entries {
        if let Some((previous, was_dir)) = seen.insert(rules.path_key(path), (path, is_dir)) {
            if was_dir && is_dir && previous == path {
                continue;
            }
            return Err(BcmrError::InvalidInput(format!(
                "multiple sources select the same destination '{}' and '{}', even with --force",
                previous.display(),
                path.display()
            )));
        }
    }
    Ok(())
}

/// Validate remote POSIX names before joining them with native local paths.
pub fn remote_entry_path(base: &Path, relative: &str) -> Result<PathBuf, BcmrError> {
    validate_remote_relative(relative, cfg!(windows))?;
    Ok(base.join(relative))
}

pub fn validate_merge_directory(path: &Path) -> Result<(), BcmrError> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() && !metadata.is_symlink() => Ok(()),
        Ok(_) => Err(BcmrError::InvalidInput(format!(
            "cannot merge into '{}': destination must be a directory, not a file or symbolic link",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Whether the spelling explicitly requests a directory on this platform.
/// Inspect the original spelling because Path components discard a final slash.
pub fn has_trailing_separator(path: &Path) -> bool {
    let last = path.as_os_str().as_encoded_bytes().last().copied();
    #[cfg(windows)]
    {
        matches!(last, Some(b'/' | b'\\'))
    }
    #[cfg(not(windows))]
    {
        last == Some(b'/')
    }
}

/// Existing directories and explicitly requested missing directories are parents.
/// An existing non-directory with a final separator remains an invalid target.
pub fn local_is_directory(path: &Path) -> Result<bool, BcmrError> {
    if !has_trailing_separator(path) {
        return match path.metadata() {
            Ok(metadata) => Ok(metadata.is_dir()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        };
    }
    // A trailing slash on a regular file can make metadata(path) report ENOTDIR.
    // Normalize components only for this probe, retaining the original CLI path.
    let without_trailing_separator: PathBuf = path.components().collect();
    match without_trailing_separator.metadata() {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(BcmrError::InvalidInput(format!(
            "Destination '{}' ends with a directory separator but is not a directory",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(BcmrError::Io(error)),
    }
}

#[cfg(test)]
mod remote_name_tests {
    use super::*;

    #[test]
    fn absolute_and_parent_entries_cannot_escape_on_any_platform() {
        for name in [
            "/outside",
            "../outside",
            "dir/../outside",
            "dir//file",
            "dir/./file",
        ] {
            assert!(validate_remote_relative(name, false).is_err(), "{name}");
            assert!(validate_remote_relative(name, true).is_err(), "{name}");
        }
    }

    #[test]
    fn windows_rejects_native_escape_and_device_names() {
        for name in [
            r"..\outside",
            r"C:\outside",
            "file:stream",
            "NUL",
            "dir/CON.txt",
            "LPT1",
            "COM¹",
            "lpt².txt",
            "LPT³.out",
            "CON .txt",
            "CONOUT$",
            "bad*name",
            "wild?",
            "a<b",
            "control\nname",
            "file.",
            "file ",
        ] {
            assert!(validate_remote_relative(name, true).is_err(), "{name}");
        }
        assert!(validate_remote_relative("dir/普通文件.txt", true).is_ok());
    }

    #[test]
    fn collision_preflight_follows_target_name_rules() {
        let distinct = |rules, a: &str, b: &str| {
            validate_targets(
                [(Path::new(a), false), (Path::new(b), false)].into_iter(),
                rules,
            )
            .is_ok()
        };
        assert!(distinct(NameRules::Exact, "ReadMe", "README"));
        assert!(distinct(NameRules::Canonical, "ReadMe", "README"));
        assert!(!distinct(NameRules::Canonical, "é", "e\u{301}"));
        assert!(!distinct(NameRules::Folded, "A/é", "a/E\u{301}"));
        assert!(!distinct(NameRules::Folded, "Straße", "STRASSE"));
        assert!(!distinct(NameRules::Folded, "Σ", "ς"));
        assert!(distinct(NameRules::Folded, "alpha", "beta"));
        let merged_dirs = [(Path::new("d"), true), (Path::new("d"), true)];
        assert!(validate_targets(merged_dirs.into_iter(), NameRules::Folded).is_ok());
        let aliases = [(Path::new("D"), true), (Path::new("d"), true)];
        assert!(validate_targets(aliases.into_iter(), NameRules::Folded).is_err());
    }

    #[test]
    fn unix_keeps_literal_backslash_colon_and_unicode_names() {
        for name in [
            r"..\outside",
            r"C:\outside",
            "dir/普通文件.txt",
            "line\nquote'file",
        ] {
            assert!(validate_remote_relative(name, false).is_ok(), "{name}");
        }
    }
}
