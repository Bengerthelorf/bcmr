use crate::cli::Commands;
use crate::core::checksum;
use crate::core::error::BcmrError;
use crate::core::io as durable_io;
use crate::core::session::Session;
use crate::ui::display::ActionType;

use super::{validate_direct_destination, DestinationObservation};
use crate::core::io::FileFingerprint;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
pub struct FileToOverwrite {
    pub path: PathBuf,
    pub is_dir: bool,
}

pub(crate) struct SelectedSources<'a>(Vec<(&'a Path, bool, FileFingerprint)>);

impl<'a> SelectedSources<'a> {
    fn read(path: &Path, link: bool) -> Result<FileFingerprint, BcmrError> {
        crate::core::interrupt::check()?;
        let metadata = if link {
            path.symlink_metadata()
        } else {
            path.metadata()
        };
        match metadata {
            Ok(metadata) if link == metadata.is_symlink() => {
                Ok(FileFingerprint::from_metadata(&metadata))
            }
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Err(BcmrError::SourceChanged(path.to_owned())),
        }
    }

    pub(crate) fn capture(
        sources: impl Iterator<Item = (&'a Path, bool)>,
    ) -> Result<Self, BcmrError> {
        sources
            .map(|(path, link)| Ok((path, link, Self::read(path, link)?)))
            .collect::<Result<Vec<_>, BcmrError>>()
            .map(Self)
    }

    pub(crate) fn check(&self) -> Result<(), BcmrError> {
        for &(path, link, ref previous) in &self.0 {
            if &Self::read(path, link)? != previous {
                return Err(BcmrError::SourceChanged(path.to_owned()));
            }
        }
        Ok(())
    }
}

pub(crate) struct OverwriteApproval(HashMap<PathBuf, Option<DestinationObservation>>);

impl OverwriteApproval {
    pub(crate) fn confirm<'a>(
        targets: impl Iterator<Item = (&'a Path, bool)> + Clone,
    ) -> anyhow::Result<Self> {
        let mut observed = HashMap::new();
        let mut files = Vec::new();
        for (path, is_dir) in targets.clone() {
            crate::core::interrupt::check()?;
            let entry = DestinationObservation::capture_for_replacement(path)?;
            if entry.is_some() {
                files.push(FileToOverwrite {
                    path: path.to_path_buf(),
                    is_dir,
                });
            }
            observed.insert(path.to_path_buf(), entry);
        }
        let approval = Self(observed);
        if !files.is_empty() {
            if !crate::app::prompts::confirm_overwrite(&files)? {
                return Err(BcmrError::Cancelled.into());
            }
            for (path, _) in targets {
                crate::core::interrupt::check()?;
                approval.check(path)?;
            }
        }
        Ok(approval)
    }

    pub(crate) fn check(&self, path: &Path) -> Result<(), BcmrError> {
        let matches = match self.0.get(path) {
            Some(Some(observed)) => observed.matches_path(path)?,
            Some(None) => DestinationObservation::capture_for_replacement(path)?.is_none(),
            None => false,
        };
        if !matches {
            return Err(BcmrError::DestinationChanged(path.to_path_buf()));
        }
        Ok(())
    }
}

pub(super) fn is_normal_write(cli: &Commands) -> bool {
    !cli.is_resume() && !cli.is_append() && !cli.is_strict()
}

pub(super) async fn check_overwrite(
    dst: &Path,
    cli: &Commands,
) -> std::result::Result<(), BcmrError> {
    match dst.symlink_metadata() {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(BcmrError::Io(error)),
    }
    if !cli.is_force() && is_normal_write(cli) {
        return Err(BcmrError::TargetExists(dst.to_path_buf()));
    }
    Ok(())
}

pub(super) fn determine_dry_run_action(
    src: &Path,
    dst: &Path,
    cli: &Commands,
) -> std::result::Result<ActionType, BcmrError> {
    let entry_metadata = match dst.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ActionType::Add);
        }
        Err(error) => return Err(BcmrError::Io(error)),
    };
    if !is_normal_write(cli) {
        let force_fresh = validate_direct_destination(dst, Some(&entry_metadata), cli.is_force())?;
        if force_fresh {
            return Ok(ActionType::Overwrite);
        }
    } else if !entry_metadata.file_type().is_file() {
        return Ok(ActionType::Overwrite);
    }
    let src_meta = src.metadata()?;
    let dst_meta = dst.metadata()?;
    let src_len = src_meta.len();
    let dst_len = dst_meta.len();

    if cli.is_strict() {
        if dst_len == src_len {
            return Ok(if files_have_same_hash(src, dst)? {
                ActionType::Skip
            } else {
                ActionType::Overwrite
            });
        } else if dst_len < src_len {
            let dst_hash = checksum::calculate_hash(dst)?;
            let src_prefix_hash = checksum::calculate_partial_hash(src, dst_len)?;
            return Ok(if dst_hash == src_prefix_hash {
                ActionType::Append
            } else {
                ActionType::Overwrite
            });
        }
        return Ok(ActionType::Overwrite);
    }

    if cli.is_append() {
        if dst_len <= src_len
            && (cli.is_verify() || matches!(cli, Commands::Move { .. }))
            && checksum::calculate_hash(dst)? != checksum::calculate_partial_hash(src, dst_len)?
        {
            return Err(BcmrError::VerificationError(dst.to_owned()));
        }
        if dst_len == src_len {
            return Ok(ActionType::Skip);
        } else if dst_len < src_len {
            return Ok(ActionType::Append);
        }
        return Err(BcmrError::InvalidInput(format!(
            "append destination is {dst_len} bytes, larger than the {src_len}-byte source"
        )));
    }

    if cli.is_resume() {
        let src_mtime = src_meta
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let src_inode = durable_io::get_inode(src).unwrap_or(0);
        if let Some(session) = Session::try_load_read_only(src, dst)?.filter(|session| {
            session.source_matches(src_len, src_mtime, src_inode)
                && session.has_valid_resume_structure()
        }) {
            let verified = session.find_verified_resume_offset(src, dst)?;
            if verified == src_len && dst_len == src_len {
                return Ok(ActionType::Skip);
            }
            return Ok(if verified > 0 {
                if dst_len > verified {
                    ActionType::Overwrite
                } else {
                    ActionType::Append
                }
            } else {
                ActionType::Overwrite
            });
        }

        if dst_len == src_len && files_have_same_hash(src, dst)? {
            return Ok(ActionType::Skip);
        }
        return Ok(ActionType::Overwrite);
    }

    Ok(ActionType::Overwrite)
}

fn files_have_same_hash(src: &Path, dst: &Path) -> Result<bool, BcmrError> {
    Ok(checksum::calculate_hash(src)? == checksum::calculate_hash(dst)?)
}
