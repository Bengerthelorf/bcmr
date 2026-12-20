//! Compare the same roots copy would select. A missing entry is a difference.
//! A failed lookup, listing or hash is an incomplete check and must fail.
use crate::core::checksum::bytes_to_hex;
use crate::core::error::BcmrError;
use crate::core::remote::{self, backend, parse_remote_path, RemotePath};
use crate::core::serve_client::ServeClient;
use crate::core::traversal;
use crate::output::{CheckResult, CheckSummary, FileDiff, Status};
use anyhow::{bail, Context, Result};
use futures::{stream, StreamExt};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Comparison {
    Auto,
    Metadata,
    Checksum,
}

#[derive(Clone, Copy)]
struct Info {
    size: u64,
    // The serve protocol currently sends seconds. Compare nanoseconds only
    // when available on both sides. Missing timestamps never prove equality.
    mtime: Option<(i64, Option<u32>)>,
    is_dir: bool,
}

impl Info {
    fn local(meta: &std::fs::Metadata, path: &Path) -> Result<Self> {
        if !(meta.is_dir() || meta.is_file()) {
            bail!("unsupported check entry '{}'", path.display());
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| (d.as_secs() as i64, Some(d.subsec_nanos())));
        Ok(Self {
            size: meta.len(),
            mtime,
            is_dir: meta.is_dir(),
        })
    }

    fn same_time(self, other: Self) -> Option<bool> {
        let (a, an) = self.mtime?;
        let (b, bn) = other.mtime?;
        Some(a == b && an.zip(bn).is_none_or(|(x, y)| x == y))
    }
}

struct Entry {
    rel_path: PathBuf,
    info: Info,
}

#[derive(Clone)]
enum Location {
    Local(PathBuf),
    Remote(RemotePath),
}

impl Location {
    async fn resolve(path: &Path) -> Result<Self> {
        let Some(mut remote) = parse_remote_path(&path.to_string_lossy()) else {
            return Ok(Self::Local(path.to_owned()));
        };
        remote.reject_unsafe()?;
        remote.expand_tilde().await?;
        remote.reject_unsafe()?;
        Ok(Self::Remote(remote))
    }

    fn name(&self) -> Result<&str> {
        match self {
            Self::Local(p) if super::copy::copies_directory_contents(p) => Ok("."),
            Self::Local(p) => p
                .file_name()
                .and_then(|name| name.to_str())
                .context("check requires a named source or an explicit directory ending in '/.'"),
            Self::Remote(r) => Ok(r.file_name()),
        }
    }

    fn child(&self, relative: &str) -> Result<Self> {
        Ok(match self {
            Self::Local(p) => {
                Self::Local(crate::core::destination::remote_entry_path(p, relative)?)
            }
            Self::Remote(r) => Self::Remote(r.join(relative)),
        })
    }

    fn label(&self) -> String {
        match self {
            Self::Local(p) => p.display().to_string(),
            Self::Remote(r) => r.display(),
        }
    }

    fn host(&self) -> Option<String> {
        match self {
            Self::Local(_) => None,
            Self::Remote(r) => Some(r.ssh_target()),
        }
    }

    fn excluded(&self, relative: &str, excludes: &[regex::Regex]) -> bool {
        if excludes.is_empty() {
            return false;
        }
        match self {
            Self::Local(root) => traversal::is_copy_excluded(root, &root.join(relative), excludes),
            Self::Remote(r) => traversal::is_remote_entry_excluded(&r.path, relative, excludes),
        }
    }

    async fn stat(&self, serve: &mut Option<ServeClient>) -> Result<Option<Info>> {
        let result = match self {
            Self::Local(p) => match std::fs::metadata(p) {
                Ok(meta) => return Ok(Some(Info::local(&meta, p)?)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // A dangling link is an unreadable target, not a missing file.
                    if p.is_symlink() {
                        bail!("broken symlink '{}'", p.display());
                    }
                    return Ok(None);
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("cannot inspect '{}'", p.display()))
                }
            },
            Self::Remote(r) => match serve {
                Some(client) => client.stat(&r.path).await.map(|(size, secs, is_dir)| Info {
                    size,
                    mtime: (secs != 0).then_some((secs as i64, None)),
                    is_dir,
                }),
                None => remote::remote_stat(r).await.map(|m| Info {
                    size: m.size,
                    mtime: None,
                    is_dir: m.is_dir,
                }),
            },
        };
        match result {
            Ok(info) => Ok(Some(info)),
            Err(error) if backend::missing(&error) => Ok(None),
            Err(error) => Err(error).with_context(|| format!("cannot inspect '{}'", self.label())),
        }
    }

    async fn entries(
        &self,
        source: &Location,
        excludes: &[regex::Regex],
        serve: &mut Option<ServeClient>,
    ) -> Result<Vec<Entry>> {
        let entries = match self {
            Self::Local(root) => {
                let root = root.clone();
                let excludes = excludes.to_vec();
                let source = source.clone();
                tokio::task::spawn_blocking(move || collect_local(&root, &source, &excludes))
                    .await??
            }
            Self::Remote(r) => {
                if !crate::config::is_json_mode() {
                    eprintln!(
                        "Scanning {}...",
                        crate::ui::utils::terminal_text(&r.display())
                    );
                }
                // A whole-tree LIST cannot prune excluded symlinks before
                // following them. Use the same selective inventory as copy.
                if let Some(client) = serve.as_mut().filter(|_| excludes.is_empty()) {
                    client
                        .list(&r.path)
                        .await?
                        .into_iter()
                        .map(|e| Entry {
                            rel_path: e.path.into(),
                            info: Info {
                                size: e.size,
                                mtime: (e.mtime != 0).then_some((e.mtime, None)),
                                is_dir: e.is_dir,
                            },
                        })
                        .collect()
                } else {
                    remote::inventory_remote_selected(r, false, |relative| {
                        source.excluded(relative, excludes)
                    })
                    .await?
                    .into_iter()
                    .filter(|e| !e.path.is_empty())
                    .map(|e| Entry {
                        rel_path: e.path.into(),
                        info: Info {
                            size: e.size,
                            mtime: None,
                            is_dir: e.is_dir,
                        },
                    })
                    .collect()
                }
            }
        };
        if matches!(self, Self::Remote(_)) {
            let mut names = std::collections::HashSet::with_capacity(entries.len());
            for entry in &entries {
                let name = entry.rel_path.to_str().context("non-UTF-8 remote path")?;
                crate::core::destination::remote_entry_path(Path::new(""), name)?;
                if !names.insert(name) {
                    bail!("duplicate remote entry in check listing");
                }
            }
        }
        Ok(entries)
    }
}

fn collect_local(root: &Path, source: &Location, excludes: &[regex::Regex]) -> Result<Vec<Entry>> {
    let selected = if excludes.is_empty() {
        traversal::copy_walk_unfiltered(root, true, 1, false)
    } else {
        traversal::copy_walk_selected(root, true, 1, false, |path| {
            let relative = path.strip_prefix(root).unwrap_or(path).to_string_lossy();
            #[cfg(windows)]
            let relative = relative.replace('\\', "/");
            source.excluded(&relative, excludes)
        })
    };
    selected
        .map(|item| {
            let entry = item?;
            let path = entry.path();
            // Compare the native path bytes, never a lossy display string.
            let relative = path.strip_prefix(root)?;
            #[cfg(windows)]
            let relative = PathBuf::from(
                relative
                    .to_str()
                    .context("invalid Windows check path")?
                    .replace('\\', "/"),
            );
            Ok(Entry {
                rel_path: relative.to_owned(),
                info: Info::local(&entry.metadata()?, path)?,
            })
        })
        .collect()
}

pub async fn run(
    sources: &[PathBuf],
    dest: &Path,
    recursive: bool,
    excludes: &[regex::Regex],
    mode: Comparison,
) -> Result<CheckResult> {
    if parse_remote_path(&dest.to_string_lossy()).is_some()
        && sources
            .iter()
            .any(|src| parse_remote_path(&src.to_string_lossy()).is_some())
    {
        bail!("Cannot check between two remote hosts");
    }
    let dest = Location::resolve(dest).await?;
    let mut report = CheckResult {
        schema_version: crate::ui::json::SCHEMA_VERSION,
        comparison: Some(match mode {
            Comparison::Auto => "auto",
            Comparison::Metadata => "metadata",
            Comparison::Checksum => "checksum",
        }),
        status: Status::Success,
        in_sync: false,
        added: Vec::new(),
        modified: Vec::new(),
        missing: Vec::new(),
        summary: CheckSummary::default(),
        error: None,
        error_kind: None,
    };
    let mut active_host = None;
    let mut serve: Option<ServeClient> = None;
    let mut destination_stat = None;
    for path in sources {
        let source = Location::resolve(path).await?;
        if source.excluded("", excludes) {
            continue;
        }
        let host = source.host().or_else(|| dest.host());
        if host != active_host {
            if let Some(client) = serve.take() {
                client.close().await.ok();
            }
            if let Some(target) = &host {
                if !backend::is_sftp(target).await? {
                    // Fallback is allowed only during capability discovery.
                    serve = match ServeClient::connect(target).await {
                        Ok(client) => Some(client),
                        Err(error) if error.prohibits_fallback() => return Err(error.into()),
                        Err(_) => None,
                    };
                }
            }
            active_host = host;
        }
        let src = source
            .stat(&mut serve)
            .await?
            .ok_or_else(|| BcmrError::SourceNotFound(path.clone()))?;
        if src.is_dir && !recursive {
            bail!(
                "Source '{}' is a directory. Use -r flag for recursive check.",
                source.label()
            );
        }
        let name = source.name()?;
        let parent = match destination_stat {
            Some(info) => info,
            None => {
                let info = dest.stat(&mut serve).await?;
                destination_stat = Some(info);
                info
            }
        };
        let is_parent = parent.is_some_and(|info| info.is_dir);
        if sources.len() > 1 && !is_parent {
            bail!("checking multiple sources requires an existing destination directory");
        }
        let (target, dst) = if is_parent && name != "." {
            let child = dest.child(name)?;
            let info = child.stat(&mut serve).await?;
            (child, info)
        } else {
            (dest.clone(), parent)
        };

        let mut candidates = Vec::new();
        let first_added = report.added.len();
        let first_modified = report.modified.len();
        let first_missing = report.missing.len();
        let compare_tree = src.is_dir && dst.is_none_or(|d| d.is_dir);
        if !compare_tree {
            compare_entry(
                Path::new(name),
                src,
                dst,
                mode,
                true,
                &mut report,
                &mut candidates,
            );
        } else {
            let left = source.entries(&source, excludes, &mut serve).await?;
            if left.is_empty() && dst.is_none() {
                report
                    .added
                    .push(difference(Path::new(name), Some(src), None));
                continue;
            }
            let right = if dst.is_some() {
                target.entries(&source, excludes, &mut serve).await?
            } else {
                Vec::new()
            };
            let mut by_name = HashMap::with_capacity(right.len());
            for entry in right {
                if by_name.insert(entry.rel_path, entry.info).is_some() {
                    bail!("duplicate destination entry in check listing");
                }
            }
            for entry in left {
                let other = by_name.remove(&entry.rel_path);
                compare_entry(
                    &entry.rel_path,
                    entry.info,
                    other,
                    mode,
                    false,
                    &mut report,
                    &mut candidates,
                );
            }
            report.missing.extend(
                by_name
                    .into_iter()
                    .map(|(name, info)| difference(&name, None, Some(info))),
            );
        }

        report.summary.hashed_files += candidates.len() as u64;
        verify_candidates(
            &source,
            &target,
            src.is_dir,
            candidates,
            &mut serve,
            &mut report.modified,
        )
        .await?;
        if compare_tree && sources.len() > 1 && name != "." {
            for diff in report.added[first_added..]
                .iter_mut()
                .chain(&mut report.modified[first_modified..])
                .chain(&mut report.missing[first_missing..])
            {
                diff.path = Path::new(name).join(&diff.path);
            }
        }
    }
    if let Some(client) = serve {
        client.close().await.ok();
    }
    for differences in [&mut report.added, &mut report.modified, &mut report.missing] {
        differences.sort_by(|a, b| a.path.cmp(&b.path));
    }
    report.summary.added = report.added.len() as u64;
    report.summary.modified = report.modified.len() as u64;
    report.summary.missing = report.missing.len() as u64;
    report.summary.total_bytes = report
        .added
        .iter()
        .chain(&report.modified)
        .filter_map(|diff| diff.src_size)
        .try_fold(0u64, u64::checked_add)
        .context("selected size exceeds u64")?;
    report.in_sync =
        report.added.is_empty() && report.modified.is_empty() && report.missing.is_empty();
    Ok(report)
}

struct Candidate {
    name: PathBuf,
    src: Info,
    dst: Info,
}

fn difference(name: &Path, src: Option<Info>, dst: Option<Info>) -> FileDiff {
    let file_size = |item: Info| (!item.is_dir).then_some(item.size);
    let src_size = src.and_then(file_size);
    let dst_size = dst.and_then(file_size);
    FileDiff {
        path: name.into(),
        size: if src.is_none() || dst.is_none() {
            src_size.or(dst_size)
        } else {
            None
        },
        src_size,
        dst_size,
        is_dir: src.or(dst).is_some_and(|info| info.is_dir),
    }
}

fn compare_entry(
    name: &Path,
    src: Info,
    dst: Option<Info>,
    mode: Comparison,
    explicit: bool,
    report: &mut CheckResult,
    hash: &mut Vec<Candidate>,
) {
    let Some(dst) = dst else {
        report.added.push(difference(name, Some(src), None));
        return;
    };
    if src.is_dir && dst.is_dir {
        return;
    }
    let same_time = src.same_time(dst);
    if src.is_dir != dst.is_dir
        || src.size != dst.size
        || (mode == Comparison::Metadata && same_time == Some(false))
    {
        report.modified.push(difference(name, Some(src), Some(dst)));
    } else if mode == Comparison::Checksum
        || (mode == Comparison::Auto && (explicit || same_time != Some(true)))
    {
        hash.push(Candidate {
            name: name.to_owned(),
            src,
            dst,
        });
    } else if same_time.is_none() {
        report.summary.size_only_matches += 1;
    } else {
        report.summary.metadata_matches += 1;
    }
}

fn hash_local(path: &Path, expected: Info) -> Result<String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A regular file replaced by a FIFO must not block verification.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .with_context(|| format!("cannot read '{}'", path.display()))?;
    let initial = file.metadata()?;
    let before = Info::local(&initial, path)?;
    if before.is_dir || before.size != expected.size || before.same_time(expected) == Some(false) {
        bail!("file changed before hashing '{}'", path.display());
    }
    let hash = crate::core::checksum::calculate_hash_file(file)
        .with_context(|| format!("cannot hash '{}'", path.display()))?;
    let current = path.metadata()?;
    let after = Info::local(&current, path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (initial.dev(), initial.ino()) != (current.dev(), current.ino()) {
            bail!("file replaced during hashing '{}'", path.display());
        }
    }
    if after.is_dir || after.size != before.size || after.same_time(before) == Some(false) {
        bail!("file changed during hashing '{}'", path.display());
    }
    Ok(hash)
}

async fn hash_remote(remote: &RemotePath, serve: &mut Option<ServeClient>) -> Result<String> {
    let result = match serve {
        Some(client) => client
            .hash(&remote.path, 0, None)
            .await
            .map(|hash| bytes_to_hex(&hash)),
        None => remote::remote_file_hash(remote, None).await,
    };
    result.with_context(|| format!("cannot hash '{remote}'"))
}

async fn verify_candidates(
    source: &Location,
    target: &Location,
    tree: bool,
    candidates: Vec<Candidate>,
    serve: &mut Option<ServeClient>,
    modified: &mut Vec<FileDiff>,
) -> Result<()> {
    let resolve = |root: &Location, name: &Path| {
        if tree {
            root.child(name.to_str().context("remote check requires UTF-8 paths")?)
        } else {
            Ok(root.clone())
        }
    };
    if let (Location::Local(src), Location::Local(dst)) = (source, target) {
        // Keep blocking disk I/O off the runtime and bound in-flight reads.
        let jobs = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(4);
        let mut pairs = stream::iter(candidates)
            .map(|pair| {
                let left = if tree {
                    src.join(&pair.name)
                } else {
                    src.clone()
                };
                let right = if tree {
                    dst.join(&pair.name)
                } else {
                    dst.clone()
                };
                tokio::task::spawn_blocking(move || -> Result<_> {
                    Ok(
                        (hash_local(&left, pair.src)? != hash_local(&right, pair.dst)?)
                            .then(|| difference(&pair.name, Some(pair.src), Some(pair.dst))),
                    )
                })
            })
            .buffered(jobs);
        while let Some(pair) = pairs.next().await {
            if let Some(diff) = pair?? {
                modified.push(diff);
            }
        }
        return Ok(());
    }

    // Serve uses a single ordered request stream. Overlap local I/O with
    // the corresponding remote hash without issuing concurrent RPCs on it.
    for pair in candidates {
        let (path, info, remote) =
            match (resolve(source, &pair.name)?, resolve(target, &pair.name)?) {
                (Location::Local(path), Location::Remote(remote)) => (path, pair.src, remote),
                (Location::Remote(remote), Location::Local(path)) => (path, pair.dst, remote),
                _ => bail!("invalid comparison endpoints"),
            };
        let (local, peer) = tokio::join!(
            tokio::task::spawn_blocking(move || hash_local(&path, info)),
            hash_remote(&remote, serve)
        );
        if local?? != peer? {
            modified.push(difference(&pair.name, Some(pair.src), Some(pair.dst)));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclude_prunes_descendants_for_both_sides() {
        let patterns = [regex::Regex::new("(^|/)logs$").unwrap()];
        for root in [
            Location::Local("src".into()),
            Location::Remote(parse_remote_path("host:src").unwrap()),
        ] {
            assert!(root.excluded("a/logs/file", &patterns));
            assert!(!root.excluded("a/keep", &patterns));
            assert!(!root.excluded("a/logs/file", &[]));
        }
    }

    #[test]
    fn comparison_uses_the_available_timestamp_precision() {
        let info = Info {
            size: 1,
            mtime: Some((7, Some(1))),
            is_dir: false,
        };
        assert_eq!(
            info.same_time(Info {
                mtime: Some((7, None)),
                ..info
            }),
            Some(true)
        );
        assert_eq!(
            info.same_time(Info {
                mtime: Some((7, Some(2))),
                ..info
            }),
            Some(false)
        );
        assert_eq!(
            info.same_time(Info {
                mtime: None,
                ..info
            }),
            None
        );
    }
}
