use super::endpoint::{Endpoint, Kind};
use super::DirectoryTransfer;
use crate::app::prompts::confirm_overwrite;
use crate::cli::Commands;
use crate::commands::copy::FileToOverwrite;
use crate::core::error::BcmrError;
use crate::core::remote::{self, RemotePath};
use anyhow::Result;
use std::path::Path;

type Target<'a> = (&'a Path, &'a RemotePath, Kind);

async fn probe_batch(paths: &[&RemotePath], script: &str) -> Result<(Vec<u8>, usize)> {
    crate::core::interrupt::check()?;
    let target = paths[0].ssh_target();
    let mut command = String::from(script);
    let mut count = 0;
    for remote in paths.iter().take(64) {
        let escaped = remote.path.replace('\'', "'\\''");
        if remote.ssh_target() != target || (count > 0 && command.len() + escaped.len() > 16 * 1024)
        {
            break;
        }
        command.push_str(" '");
        command.push_str(&escaped);
        command.push('\'');
        count += 1;
    }
    let output = remote::metadata_command(&target, command).await?;
    Ok((output, count))
}

/// Send quoted paths as positional parameters. A fixed-width reply prevents
/// whitespace, newlines, and other filename data from affecting response order.
async fn remote_existing_kinds(targets: &[Target<'_>]) -> Result<Vec<Option<bool>>> {
    const SCRIPT: &str = r#"sh -c 'for path do
if [ -L "$path" ]; then printf l
elif [ -d "$path" ]; then printf d
elif [ -e "$path" ]; then printf f
else printf n
fi
done' bcmr-overwrite-probe"#;
    let paths: Vec<_> = targets.iter().map(|(_, remote, _)| *remote).collect();
    let mut pending = paths.as_slice();
    let mut result = Vec::with_capacity(targets.len());
    while let Some(first) = pending.first() {
        let target = first.ssh_target();
        let (output, count) = probe_batch(pending, SCRIPT).await?;
        if output.len() != count {
            anyhow::bail!("incomplete remote destination probe on '{target}'");
        }
        for kind in output {
            result.push(match kind {
                b'n' => None,
                b'd' => Some(true),
                b'f' | b'l' => Some(false),
                _ => anyhow::bail!("invalid remote destination metadata on '{target}'"),
            });
        }
        pending = &pending[count..];
    }
    Ok(result)
}

async fn approval_stamps(mut paths: &[&RemotePath]) -> Result<Vec<Vec<u8>>> {
    const SCRIPT: &str = r#"sh -c '
export LC_ALL=C
if stat -c "%d" . >/dev/null 2>&1; then style=gnu
elif stat -f "%d" . >/dev/null 2>&1; then style=bsd
else exit 1; fi
for path do
    case "$path" in /*) ;; *) path=./$path ;; esac
    if [ -L "$path" ]; then printf l
    elif [ -d "$path" ]; then printf d
    elif [ -e "$path" ]; then printf f
    else echo n; continue; fi
    if [ "$style" = gnu ]; then stat -c "%d:%i:%f:%s:%y:%z" "$path" || exit 1
    else stat -f "%d:%i:%p:%z:%.9Fm:%.9Fc" "$path" || exit 1; fi
done' bcmr-overwrite-approval"#;
    let mut stamps = Vec::with_capacity(paths.len());
    while !paths.is_empty() {
        let (output, count) = probe_batch(paths, SCRIPT).await?;
        let mut records = output.split(|byte| *byte == b'\n');
        for _ in 0..count {
            let record = records.next().unwrap_or_default();
            if record != b"n"
                && !(matches!(record.first(), Some(b'd' | b'f' | b'l'))
                    && record.len() <= 256
                    && record.split(|byte| *byte == b':').count() >= 6)
            {
                anyhow::bail!("invalid remote overwrite approval metadata");
            }
            stamps.push(record.to_vec());
        }
        if records.next() != Some(&[][..]) || records.next().is_some() {
            anyhow::bail!("incomplete remote overwrite approval metadata");
        }
        paths = &paths[count..];
    }
    Ok(stamps)
}

pub(super) async fn confirm_ssh_overwrites(targets: &[(&RemotePath, bool)]) -> Result<()> {
    let paths: Vec<_> = targets.iter().map(|(remote, _)| *remote).collect();
    let before = approval_stamps(&paths).await?;
    let mut overwrites = Vec::new();
    for ((remote, directory), stamp) in targets.iter().zip(&before) {
        if stamp == b"n" {
            continue;
        }
        if *directory != (stamp[0] == b'd') {
            return Err(BcmrError::DestinationChanged(remote.display().into()).into());
        }
        if !directory {
            overwrites.push(FileToOverwrite {
                path: remote.display().into(),
                is_dir: false,
            });
        }
    }
    if overwrites.is_empty() {
        return Ok(());
    }
    overwrites.sort_by(|left, right| left.path.cmp(&right.path));
    overwrites.dedup_by(|left, right| left.path == right.path);
    if !confirm_overwrite(&overwrites)? {
        return Err(BcmrError::Cancelled.into());
    }
    let after = approval_stamps(&paths).await?;
    for ((path, original), current) in paths.iter().zip(before).zip(after) {
        if original != current {
            return Err(BcmrError::DestinationChanged(path.display().into()).into());
        }
    }
    Ok(())
}

fn local_existing_kind(path: &Path) -> Result<Option<bool>> {
    match path.symlink_metadata() {
        Ok(metadata) => Ok(Some(metadata.is_dir())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Reject self-overwrites and obtain one approval before any destination writes.
/// Cancellation is an error, as for local copy, so move cleanup cannot run.
pub(super) async fn confirm_remote_overwrites<'a>(
    args: &Commands,
    upload: bool,
    directories: &'a [DirectoryTransfer],
    leaves: impl Iterator<Item = Target<'a>> + Clone,
) -> Result<()> {
    let overwrite = args.is_force() || args.is_resume() || args.is_append() || args.is_strict();
    let prompt = args.should_prompt_for_overwrite() && !args.is_dry_run();
    let dirs = directories.iter().map(|directory| {
        (
            directory.local_path.as_path(),
            &directory.remote,
            Kind::Directory,
        )
    });
    let mut targets = dirs.chain(leaves.clone().take_while(|_| overwrite));
    // Only read the targets selected by the execution plan. In particular a
    // second inventory could introduce new, unapproved overwrites.
    let mut existing_leaf = false;
    loop {
        let group: Vec<_> = targets.by_ref().take(64).collect();
        if group.is_empty() {
            break;
        }
        crate::core::interrupt::check()?;
        let kinds = if upload {
            remote_existing_kinds(&group).await?
        } else {
            group
                .iter()
                .map(|(local, _, _)| local_existing_kind(local))
                .collect::<Result<Vec<_>>>()?
        };
        for ((local, remote, kind), existing) in group.into_iter().zip(kinds) {
            let Some(is_dir) = existing else { continue };
            if kind == Kind::Directory {
                if !is_dir {
                    let path = if upload {
                        remote.display()
                    } else {
                        local.display().to_string()
                    };
                    return Err(BcmrError::InvalidInput(format!(
                        "cannot merge into '{path}': destination must be a directory, not a file or symbolic link"
                    )).into());
                }
                continue;
            }
            if !is_dir && kind == Kind::File {
                let local = Endpoint::Local(local.to_owned());
                let remote = Endpoint::Ssh(remote.clone());
                let (source, target) = if upload {
                    (&local, &remote)
                } else {
                    (&remote, &local)
                };
                super::composite::validate_regular_file_pair(source, target).await?;
            }
            existing_leaf = true;
        }
    }
    if prompt && upload && existing_leaf {
        let selected = crate::commands::copy::SelectedSources::capture(
            directories
                .iter()
                .map(|directory| (directory.local_path.as_path(), false))
                .chain(
                    leaves
                        .clone()
                        .map(|(local, _, kind)| (local, kind == Kind::Link)),
                ),
        )?;
        let targets = directories
            .iter()
            .map(|directory| (&directory.remote, true))
            .chain(leaves.map(|(_, remote, _)| (remote, false)))
            .collect::<Vec<_>>();
        confirm_ssh_overwrites(&targets).await?;
        selected.check()?;
    } else if prompt && !upload {
        crate::commands::copy::OverwriteApproval::confirm(
            leaves.map(|(local, _, _)| (local, false)),
        )?;
        for directory in directories {
            crate::core::destination::validate_merge_directory(&directory.local_path)?;
        }
    }
    Ok(())
}
