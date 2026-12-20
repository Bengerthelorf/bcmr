use crate::cli::Commands;
use crate::core::error::BcmrError;
use crate::core::traversal;
use crate::ui::display::{print_dry_run, ActionType};

use std::path::{Path, PathBuf};

use super::overwrite::{determine_dry_run_action, OverwriteApproval};

#[cfg_attr(test, derive(Debug))]
pub enum PlanEntry {
    CreateDir {
        src: PathBuf,
        dst: PathBuf,
        permissions: std::fs::Permissions,
    },
    CopyFile {
        size: u64,
        src: PathBuf,
        dst: PathBuf,
    },
    Symlink {
        src: PathBuf,
        dst: PathBuf,
        target: PathBuf,
        kind: SymlinkKind,
    },
}

impl PlanEntry {
    fn source(&self) -> (&Path, bool) {
        match self {
            Self::Symlink { src, .. } => (src, true),
            Self::CreateDir { src, .. } | Self::CopyFile { src, .. } => (src, false),
        }
    }

    fn size(&self) -> u64 {
        match self {
            Self::CopyFile { size, .. } => *size,
            _ => 0,
        }
    }

    fn target(&self) -> (&Path, bool) {
        match self {
            Self::CreateDir { dst, .. } => (dst, true),
            Self::CopyFile { dst, .. } | Self::Symlink { dst, .. } => (dst, false),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SymlinkKind {
    File,
    Directory,
}

fn symlink_entry_metadata(
    path: &Path,
) -> std::result::Result<Option<std::fs::Metadata>, BcmrError> {
    match path.symlink_metadata() {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(BcmrError::Io(error)),
    }
}

#[cfg(windows)]
fn scanned_symlink_kind(path: &Path, metadata: &std::fs::Metadata) -> SymlinkKind {
    use std::os::windows::fs::MetadataExt;

    let _ = path;
    windows_symlink_kind_from_attributes(metadata.file_attributes())
}

#[cfg(not(windows))]
fn scanned_symlink_kind(path: &Path, _metadata: &std::fs::Metadata) -> SymlinkKind {
    match path.metadata() {
        Ok(metadata) if metadata.is_dir() => SymlinkKind::Directory,
        _ => SymlinkKind::File,
    }
}

#[cfg(any(windows, test))]
pub(crate) fn windows_symlink_kind_from_attributes(attributes: u32) -> SymlinkKind {
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        SymlinkKind::Directory
    } else {
        SymlinkKind::File
    }
}

pub struct CopyPlan {
    pub entries: Vec<PlanEntry>,
    pub total_size: u64,
    pub source_sizes: Vec<u64>,
}

impl CopyPlan {
    pub(crate) fn confirm_overwrites(&self) -> anyhow::Result<OverwriteApproval> {
        let sources = super::SelectedSources::capture(self.entries.iter().map(PlanEntry::source))?;
        let approval = OverwriteApproval::confirm(self.entries.iter().map(PlanEntry::target))?;
        sources.check()?;
        Ok(approval)
    }

    pub fn has_regular_files(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| matches!(entry, PlanEntry::CopyFile { .. }))
    }
}

pub(crate) fn is_dst_self_or_under_src(src: &Path, dst: &Path) -> std::io::Result<bool> {
    let src_canon = src.canonicalize()?;
    // Start from an absolute path. Popping the only component of a relative
    // destination would otherwise lose the current directory as an ancestor.
    let mut probe = std::path::absolute(dst)?;
    loop {
        match probe.canonicalize() {
            Ok(ancestor) => return Ok(ancestor.starts_with(&src_canon)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Only strip a missing, named child. A dangling link or a
                // missing/../ component must not bypass the containment check.
                if probe.file_name().is_none() || probe.symlink_metadata().is_ok() || !probe.pop() {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn refuse_same_file_copy(
    src: &Path,
    dst: &Path,
    preserve_link: bool,
) -> Result<(), BcmrError> {
    if symlink_entry_metadata(dst)?.is_none() {
        return Ok(());
    }
    let same_entry = crate::core::move_file::same_entry(src, dst)?;
    // Compare metadata without opening special destinations such as FIFOs.
    // A normal forced copy may safely replace their directory entry.
    let same_referent = !preserve_link && crate::core::move_file::same_referent(src, dst);
    if same_entry || same_referent {
        return Err(BcmrError::InvalidInput(format!(
            "cannot copy '{}' onto the same file '{}'",
            src.display(),
            dst.display()
        )));
    }
    Ok(())
}

pub(crate) fn copies_directory_contents(src: &Path) -> bool {
    // Path::file_name normalizes away a final '.', losing the user's explicit
    // contents spelling. A plain trailing slash still retains the basename.
    src.as_os_str()
        .as_encoded_bytes()
        .rsplit(|byte| *byte == b'/' || cfg!(windows) && *byte == b'\\')
        .find(|component| !component.is_empty())
        == Some(b".")
}

#[derive(Default)]
struct ScanOptions {
    exact_destination: bool,
    inventory: Option<traversal::LocalInventory>,
}

pub(super) fn scan_sources(
    sources: &[PathBuf],
    dst: &Path,
    recursive: bool,
    no_deref: bool,
    excludes: &[regex::Regex],
    mut on_entry: impl FnMut(PlanEntry, u64) -> std::result::Result<(), BcmrError>,
) -> std::result::Result<(), BcmrError> {
    scan_sources_into(
        sources,
        dst,
        recursive,
        no_deref,
        excludes,
        ScanOptions::default(),
        |_, entry| {
            let size = entry.size();
            on_entry(entry, size)
        },
    )
}

fn scan_sources_into(
    sources: &[PathBuf],
    dst: &Path,
    recursive: bool,
    no_deref: bool,
    excludes: &[regex::Regex],
    options: ScanOptions,
    mut on_entry: impl FnMut(usize, PlanEntry) -> std::result::Result<(), BcmrError>,
) -> std::result::Result<(), BcmrError> {
    let dst_is_dir =
        !options.exact_destination && crate::core::destination::local_is_directory(dst)?;
    for (index, src) in sources.iter().enumerate() {
        crate::core::interrupt::check()?;
        let mut emit_entry = |entry| {
            match &entry {
                PlanEntry::CopyFile { src, dst, .. } => refuse_same_file_copy(src, dst, false)?,
                PlanEntry::Symlink { src, dst, .. } => refuse_same_file_copy(src, dst, true)?,
                PlanEntry::CreateDir { dst, .. } => {
                    crate::core::destination::validate_merge_directory(dst)?;
                }
            }
            on_entry(index, entry)
        };
        if traversal::is_copy_excluded(src, src, excludes) {
            continue;
        }

        let source = if no_deref {
            src.symlink_metadata()
        } else {
            src.metadata()
        };
        let source = source.map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => BcmrError::SourceNotFound(src.clone()),
            _ => error.into(),
        })?;
        if no_deref && source.is_symlink() {
            let target = std::fs::read_link(src).map_err(BcmrError::Io)?;
            let kind = scanned_symlink_kind(src, &source);
            let dst_path = if dst_is_dir {
                dst.join(
                    src.file_name()
                        .ok_or_else(BcmrError::invalid_source_file_name)?,
                )
            } else {
                dst.to_path_buf()
            };
            emit_entry(PlanEntry::Symlink {
                src: src.clone(),
                dst: dst_path,
                target,
                kind,
            })?;
            continue;
        }

        if source.is_file() {
            let dst_path = if dst_is_dir {
                dst.join(
                    src.file_name()
                        .ok_or_else(BcmrError::invalid_source_file_name)?,
                )
            } else {
                dst.to_path_buf()
            };

            let size = source.len();
            emit_entry(PlanEntry::CopyFile {
                size,
                src: src.clone(),
                dst: dst_path,
            })?;
        } else if recursive && source.is_dir() {
            let src_name = if copies_directory_contents(src) {
                None
            } else {
                Some(
                    src.file_name()
                        .ok_or_else(BcmrError::invalid_source_dir_name)?,
                )
            };
            let new_dst = match (dst_is_dir, src_name) {
                (true, Some(name)) => dst.join(name),
                _ => dst.to_path_buf(),
            };

            if is_dst_self_or_under_src(src, &new_dst)? {
                return Err(BcmrError::InvalidInput(format!(
                    "cannot copy directory '{}' into itself ('{}')",
                    src.display(),
                    new_dst.display()
                )));
            }

            emit_entry(PlanEntry::CreateDir {
                src: src.clone(),
                dst: new_dst.clone(),
                permissions: source.permissions(),
            })?;

            for entry in traversal::transfer_walk(
                src,
                true,
                true,
                no_deref,
                excludes,
                options.inventory.as_ref(),
            ) {
                crate::core::interrupt::check()?;
                let entry = entry?;
                let path = entry.path();
                let relative = path.strip_prefix(src)?;
                let target = new_dst.join(relative);

                // One metadata lookup supplies both type and length. Reject
                // a changed file type rather than silently losing a subtree.
                let metadata = entry.metadata()?;
                if entry.file_type() != metadata.file_type() {
                    return Err(BcmrError::InvalidInput(format!(
                        "source type changed during scan: '{}'",
                        path.display()
                    )));
                }
                if no_deref && metadata.is_symlink() {
                    let link_target = std::fs::read_link(path).map_err(BcmrError::Io)?;
                    emit_entry(PlanEntry::Symlink {
                        src: path.to_path_buf(),
                        dst: target,
                        target: link_target,
                        kind: scanned_symlink_kind(path, &metadata),
                    })?;
                } else if metadata.is_dir() {
                    emit_entry(PlanEntry::CreateDir {
                        src: path.to_path_buf(),
                        dst: target,
                        permissions: metadata.permissions(),
                    })?;
                } else if metadata.is_file() {
                    let size = metadata.len();
                    emit_entry(PlanEntry::CopyFile {
                        size,
                        src: path.to_path_buf(),
                        dst: target,
                    })?;
                } else {
                    return Err(BcmrError::InvalidInput(format!(
                        "unsupported source entry '{}'",
                        path.display()
                    )));
                }
            }
        } else if source.is_dir() {
            return Err(BcmrError::InvalidInput(format!(
                "Source '{}' is a directory. Use -r flag for recursive copy.",
                src.display()
            )));
        } else {
            return Err(BcmrError::InvalidInput(format!(
                "unsupported source entry '{}'",
                src.display()
            )));
        }
    }

    Ok(())
}

fn plan_copy_sync(
    sources: Vec<PathBuf>,
    dst: PathBuf,
    recursive: bool,
    no_deref: bool,
    excludes: Vec<regex::Regex>,
    options: ScanOptions,
) -> std::result::Result<CopyPlan, BcmrError> {
    let mut entries = Vec::new();
    let mut total_size = 0u64;
    let mut source_sizes = vec![0u64; sources.len()];

    scan_sources_into(
        &sources,
        &dst,
        recursive,
        no_deref,
        &excludes,
        options,
        |index, entry| {
            let size = entry.size();
            total_size = total_size.checked_add(size).ok_or_else(|| {
                BcmrError::InvalidInput("selected source size exceeds u64".into())
            })?;

            source_sizes[index] += size;
            entries.push(entry);
            Ok(())
        },
    )?;

    if entries.len() > 1 {
        let rules = crate::core::destination::NameRules::local(&dst);
        crate::core::destination::validate_targets(entries.iter().map(PlanEntry::target), rules)?;
    }
    Ok(CopyPlan {
        entries,
        total_size,
        source_sizes,
    })
}

pub async fn plan_copy(
    sources: &[PathBuf],
    dst: &Path,
    recursive: bool,
    no_deref: bool,
    excludes: &[regex::Regex],
    inventory: Option<traversal::LocalInventory>,
) -> std::result::Result<CopyPlan, BcmrError> {
    let sources = sources.to_vec();
    let dst = dst.to_path_buf();
    let excludes = excludes.to_vec();
    tokio::task::spawn_blocking(move || {
        plan_copy_sync(
            sources,
            dst,
            recursive,
            no_deref,
            excludes,
            ScanOptions {
                exact_destination: false,
                inventory,
            },
        )
    })
    .await?
}

/// Plan a resolved final target, without interpreting an existing directory as
/// another parent container. Used after move destination inference.
pub async fn plan_copy_exact(
    source: &Path,
    final_dst: &Path,
    recursive: bool,
    no_deref: bool,
    excludes: &[regex::Regex],
    inventory: Option<traversal::LocalInventory>,
) -> std::result::Result<CopyPlan, BcmrError> {
    let sources = vec![source.to_path_buf()];
    let dst = final_dst.to_path_buf();
    let excludes = excludes.to_vec();
    tokio::task::spawn_blocking(move || {
        plan_copy_sync(
            sources,
            dst,
            recursive,
            no_deref,
            excludes,
            ScanOptions {
                exact_destination: true,
                inventory,
            },
        )
    })
    .await?
}

pub fn dry_run_plan(plan: &CopyPlan, cli: &Commands) -> std::result::Result<(), BcmrError> {
    use crate::ui::utils::terminal_path;
    for entry in &plan.entries {
        match entry {
            PlanEntry::CreateDir { src, dst, .. } => {
                if !dst.try_exists()? {
                    if crate::config::is_json_mode() {
                        crate::ui::json::emit_path_plan("add", src, Some(dst), "directory", None)?;
                        continue;
                    }
                    print_dry_run(
                        ActionType::Add,
                        &terminal_path(src),
                        Some(&format!("(DIR) -> {}", terminal_path(dst))),
                    )?;
                }
            }
            PlanEntry::CopyFile { src, dst, size } => {
                let action = determine_dry_run_action(src, dst, cli)?;
                if crate::config::is_json_mode() {
                    crate::ui::json::emit_path_plan(
                        &action.to_string().to_ascii_lowercase(),
                        src,
                        Some(dst),
                        "file",
                        Some(*size),
                    )?;
                } else {
                    print_dry_run(action, &terminal_path(src), Some(&terminal_path(dst)))?;
                }
            }
            PlanEntry::Symlink {
                src,
                dst,
                target,
                kind,
            } => {
                let action = if symlink_entry_metadata(dst)?.is_some() {
                    super::symlinks::check_symlink_overwrite(dst, *kind, cli)?;
                    ActionType::Overwrite
                } else {
                    ActionType::Add
                };
                if crate::config::is_json_mode() {
                    crate::ui::json::emit_path_plan(
                        &action.to_string().to_ascii_lowercase(),
                        src,
                        Some(dst),
                        "symlink",
                        None,
                    )?;
                    continue;
                }
                print_dry_run(
                    action,
                    &terminal_path(src),
                    Some(&format!(
                        "(SYMLINK -> {}) -> {}",
                        terminal_path(target),
                        terminal_path(dst)
                    )),
                )?;
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod scan_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn collect(src: &PathBuf, dst: &Path, recursive: bool, no_deref: bool) -> Vec<PlanEntry> {
        let mut out = Vec::new();
        scan_sources(
            std::slice::from_ref(src),
            dst,
            recursive,
            no_deref,
            &[],
            |entry, _| {
                out.push(entry);
                Ok(())
            },
        )
        .unwrap();
        out
    }

    fn write(p: &Path, body: &[u8]) {
        std::fs::write(p, body).unwrap();
    }

    #[test]
    fn scan_emits_symlink_entry_for_top_level_link() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("target.txt"), b"x");
        let link = dir.path().join("link.txt");
        symlink("target.txt", &link).unwrap();
        let dst = dir.path().join("dst");
        std::fs::create_dir(&dst).unwrap();

        let entries = collect(&link, &dst, false, true);
        assert_eq!(entries.len(), 1);
        match &entries[0] {
            PlanEntry::Symlink {
                src,
                dst: d,
                target,
                kind,
            } => {
                assert_eq!(src, &link);
                assert_eq!(d, &dst.join("link.txt"));
                assert_eq!(target, std::path::Path::new("target.txt"));
                assert_eq!(*kind, SymlinkKind::File);
            }
            other => panic!("expected Symlink, got {other:?}"),
        }
    }

    #[test]
    fn scan_without_no_deref_emits_copyfile_for_link() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("target.txt"), b"x");
        let link = dir.path().join("link.txt");
        symlink("target.txt", &link).unwrap();
        let dst = dir.path().join("dst");
        std::fs::create_dir(&dst).unwrap();

        let entries = collect(&link, &dst, false, false);
        assert_eq!(entries.len(), 1);
        assert!(matches!(entries[0], PlanEntry::CopyFile { .. }));
    }

    #[test]
    fn windows_symlink_attributes_preserve_scanned_kind() {
        assert_eq!(windows_symlink_kind_from_attributes(0), SymlinkKind::File);
        assert_eq!(
            windows_symlink_kind_from_attributes(0x10),
            SymlinkKind::Directory
        );
    }

    #[test]
    fn scan_recursive_emits_symlink_inside_tree() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("tree");
        std::fs::create_dir(&src).unwrap();
        write(&src.join("a.txt"), b"a");
        symlink("a.txt", src.join("rel.lnk")).unwrap();
        let dst = dir.path().join("dst");
        std::fs::create_dir(&dst).unwrap();

        let entries = collect(&src, &dst, true, true);
        let symlink_entries: Vec<_> = entries
            .iter()
            .filter(|e| matches!(e, PlanEntry::Symlink { .. }))
            .collect();
        assert_eq!(
            symlink_entries.len(),
            1,
            "expected exactly one Symlink entry"
        );
        let copy_entries: Vec<_> = entries
            .iter()
            .filter(|e| matches!(e, PlanEntry::CopyFile { .. }))
            .collect();
        assert_eq!(copy_entries.len(), 1);
    }

    #[test]
    fn scan_propagates_non_not_found_symlink_metadata_errors() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("regular-file");
        write(&blocker, b"x");
        let impossible = blocker.join("child");

        let error = scan_sources(
            std::slice::from_ref(&impossible),
            &dir.path().join("dst"),
            false,
            true,
            &[],
            |_, _| Ok(()),
        )
        .unwrap_err();
        match error {
            BcmrError::Io(error) => {
                assert_eq!(error.kind(), std::io::ErrorKind::NotADirectory);
            }
            other => panic!("expected propagated IO error, got {other:?}"),
        }
    }

    #[test]
    fn scan_recursive_rejects_dst_equal_to_src() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("over");
        std::fs::create_dir(&src).unwrap();
        write(&src.join("file.txt"), b"data");

        let err = scan_sources(
            std::slice::from_ref(&src),
            &src,
            true,
            false,
            &[],
            |_, _| Ok(()),
        )
        .unwrap_err();
        assert!(format!("{err}").contains("into itself"), "got: {err}");
    }

    #[test]
    fn scan_recursive_rejects_dst_under_src() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("over");
        std::fs::create_dir(&src).unwrap();
        let dst = src.join("sub");

        let err = scan_sources(
            std::slice::from_ref(&src),
            &dst,
            true,
            false,
            &[],
            |_, _| Ok(()),
        )
        .unwrap_err();
        assert!(format!("{err}").contains("into itself"), "got: {err}");
    }

    #[test]
    fn scan_recursive_allows_sibling_dst() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("over");
        std::fs::create_dir(&src).unwrap();
        write(&src.join("file.txt"), b"data");
        let dst = dir.path().join("elsewhere");
        std::fs::create_dir(&dst).unwrap();

        let entries = collect(&src, &dst, true, false);
        assert!(!entries.is_empty());
    }

    #[test]
    fn scan_emits_symlink_for_dangling_link() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("broken.lnk");
        symlink("nonexistent", &link).unwrap();
        let dst = dir.path().join("dst");
        std::fs::create_dir(&dst).unwrap();

        let entries = collect(&link, &dst, false, true);
        assert_eq!(entries.len(), 1);
        match &entries[0] {
            PlanEntry::Symlink { target, .. } => {
                assert_eq!(target, std::path::Path::new("nonexistent"));
            }
            other => panic!("expected Symlink, got {other:?}"),
        }
    }
}
