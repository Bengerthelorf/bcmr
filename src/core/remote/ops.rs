use super::ssh_cmd::{command_error_message, shell_escape, ssh_command};
use super::{backend, sftp_ops};
use super::{parse_remote_path, RemoteFileInfo, RemotePath};
use crate::core::error::BcmrError;
use tokio::io::AsyncReadExt;

fn option_safe_path(path: &str) -> String {
    if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("./{path}")
    }
}

pub async fn validate_ssh_connection(remote: &RemotePath) -> Result<(), BcmrError> {
    let target = remote.ssh_target();
    if backend::is_sftp(&target).await? {
        backend::session(&target).await?;
        return Ok(());
    }
    // Automatic selection already ran a successful command on this host.
    if !backend::forced_ssh() {
        return Ok(());
    }
    let output = super::ssh_cmd::capture_metadata(ssh_command(&target).arg("echo ok")).await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(BcmrError::InvalidInput(command_error_message(
            output.status,
            &stderr,
            &format!("Cannot connect to '{}'", target),
        )));
    }
    Ok(())
}

pub async fn remote_file_size(remote: &RemotePath) -> Result<Option<u64>, BcmrError> {
    if backend::is_sftp(&remote.ssh_target()).await? {
        return match sftp_ops::attrs(remote, true).await {
            Ok(attrs) => Ok(attrs.size),
            Err(error) if backend::missing(&error) => Ok(None),
            Err(error) => Err(error),
        };
    }
    let output = super::ssh_cmd::capture_metadata(ssh_command(&remote.ssh_target())
        .arg(format!(
            "export LC_ALL=C; if stat -c '%s' . >/dev/null 2>&1; then stat -c '%s' '{0}'; else stat -f '%z' '{0}'; fi",
            shell_escape(&option_safe_path(&remote.path))
        ))).await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if output.status.code() == Some(1)
            && stderr.trim_end().ends_with("No such file or directory")
        {
            return Ok(None);
        }
        return Err(backend::invalid(command_error_message(
            output.status,
            &stderr,
            &format!("Cannot probe file size for '{remote}'"),
        )));
    }
    let size = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u64>()
        .map_err(|_| backend::invalid(format!("Invalid file size for '{remote}'")))?;
    Ok(Some(size))
}

pub async fn remote_stat(remote: &RemotePath) -> Result<RemoteFileInfo, BcmrError> {
    stat_path(remote, false).await
}

async fn stat_path(remote: &RemotePath, allow_dangling: bool) -> Result<RemoteFileInfo, BcmrError> {
    if backend::is_sftp(&remote.ssh_target()).await? {
        let attrs = sftp_ops::attrs(remote, true).await?;
        if !attrs.is_file() && !attrs.is_dir() {
            return Err(backend::invalid(format!(
                "unsupported remote file type for '{remote}'"
            )));
        }
        let size = match attrs.size {
            Some(size) => size,
            None if attrs.is_dir() => 0,
            None => {
                return Err(backend::invalid(format!(
                    "missing SFTP file size for '{remote}'"
                )))
            }
        };
        return Ok(RemoteFileInfo {
            is_dir: attrs.is_dir(),
            size,
        });
    }
    let escaped = shell_escape(&option_safe_path(&remote.path));
    // Detect the dialect separately so an error on the actual path cannot
    // turn into a successful invocation of a different stat operation.
    let output = super::ssh_cmd::capture_metadata(ssh_command(&remote.ssh_target())
        .arg(format!(
            "export LC_ALL=C; if stat -L -c '%s' . >/dev/null 2>&1; then stat -L -c '%F %s' '{0}'; else stat -L -f '%HT %z' '{0}'; fi",
            escaped
        )))
        .await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = command_error_message(
            output.status,
            &stderr,
            &format!("Cannot stat remote path '{remote}'"),
        );
        if output.status.code() == Some(1)
            && stderr.trim_end().ends_with("No such file or directory")
        {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, message).into());
        }
        return Err(backend::invalid(message));
    }
    parse_remote_stat(&output.stdout, allow_dangling)
        .ok_or_else(|| backend::invalid(format!("invalid remote stat response for '{remote}'")))
}

fn parse_remote_stat(bytes: &[u8], allow_dangling: bool) -> Option<RemoteFileInfo> {
    let line = std::str::from_utf8(bytes).ok()?.trim_end();
    let (kind, raw_size) = line.rsplit_once(' ')?;
    let size = raw_size.parse().ok()?;
    let is_dir = match kind {
        "directory" | "Directory" => true,
        "regular file" | "regular empty file" | "Regular File" => false,
        // BSD stat -L may successfully return lstat data on ENOENT.
        // Treat that entry as a leaf only for container selection.
        "Symbolic Link" if allow_dangling => false,
        _ => return None,
    };
    Some(RemoteFileInfo { is_dir, size })
}

pub async fn remote_total_size(remote: &RemotePath, recursive: bool) -> Result<u64, BcmrError> {
    if backend::is_sftp(&remote.ssh_target()).await? {
        let entries = sftp_ops::inventory(remote, false, &[]).await?;
        if entries.first().is_some_and(|entry| entry.is_dir) && !recursive {
            return Err(backend::invalid(
                "Remote source is a directory. Use -r flag for recursive copy.",
            ));
        }
        return entries
            .iter()
            .filter(|entry| !entry.is_dir)
            .try_fold(0u64, |total, entry| {
                total
                    .checked_add(entry.size)
                    .ok_or_else(|| backend::invalid("remote total size overflow"))
            });
    }
    let info = remote_stat(remote).await?;

    if !info.is_dir {
        return Ok(info.size);
    }

    if !recursive {
        return Err(BcmrError::InvalidInput(format!(
            "Remote source '{}' is a directory. Use -r flag for recursive copy.",
            remote
        )));
    }

    let escaped = shell_escape(&option_safe_path(&remote.path));
    let output = super::ssh_cmd::capture_metadata(
        ssh_command(&remote.ssh_target()).arg(format!("LC_ALL=C du -sk '{}' 2>/dev/null", escaped)),
    )
    .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(BcmrError::InvalidInput(command_error_message(
            output.status,
            &stderr,
            &format!("Cannot compute size of remote path '{}'", remote),
        )));
    }

    let kbs: u64 = String::from_utf8_lossy(&output.stdout)
        .split_ascii_whitespace()
        .next()
        .and_then(|t| t.parse::<u64>().ok())
        .ok_or_else(|| backend::invalid("invalid remote disk usage response"))?;

    kbs.checked_mul(1024)
        .ok_or_else(|| backend::invalid("remote disk usage overflow"))
}

// Probe extensions before producing any listing bytes: falling back after a
// partially successful find could duplicate entries or conceal traversal errors.
// Paths are positional arguments throughout, never shell programs. BSD stat
// does not interpret \\0 in its format, so printf owns the NUL framing.
const REMOTE_LIST_SCRIPT: &str = r#"
case "$1" in /*) root=$1 ;; *) root=./$1 ;; esac
CDPATH= cd "$root" || exit 1
if find . -maxdepth 0 -printf '' >/dev/null 2>&1; then
    if [ "$2" = shallow ]; then
        find . -mindepth 1 -maxdepth 1 -printf '%P\0%s\0%y\0'
    else
        find . -mindepth 1 -printf '%P\0%s\0%y\0'
    fi
else
    if LC_ALL=C stat -c '%s %F' . >/dev/null 2>&1; then
        style=gnu
    elif LC_ALL=C stat -f '%z %HT' . >/dev/null 2>&1; then
        style=bsd
    else
        printf '%s\n' 'Cannot read directory metadata with remote stat' >&2
        exit 1
    fi
    if [ "$2" = shallow ]; then set -- -prune; else set --; fi
    find . ! -path . "$@" -exec sh -c '
        style=$1
        shift
        for path in "$@"; do
            if [ "$style" = gnu ]; then
                metadata=$(LC_ALL=C stat -c "%s %F" "$path") || exit 1
            else
                metadata=$(LC_ALL=C stat -f "%z %HT" "$path") || exit 1
            fi
            size=${metadata%% *}
            kind=${metadata#* }
            case "$kind" in directory|Directory) kind=d ;; *) kind=f ;; esac
            printf "%s\000%s\000%s\000" "${path#./}" "$size" "$kind" || exit 1
        done
    ' bcmr-list "$style" {} +
fi
"#;

fn parse_remote_listing(raw: &[u8]) -> Result<Vec<(String, u64, bool)>, &'static str> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    if !raw.ends_with(&[0]) {
        return Err("listing is missing its final NUL delimiter");
    }
    let mut fields = raw[..raw.len() - 1].split(|byte| *byte == 0);
    let mut entries = Vec::new();
    while let Some(path) = fields.next() {
        let (Some(size), Some(kind)) = (fields.next(), fields.next()) else {
            return Err("listing contains an incomplete entry");
        };
        let path = std::str::from_utf8(path).map_err(|_| "listing path is not UTF-8")?;
        // Remote names use '/' even when the client runs on Windows. Native
        // Path components would mistake valid remote backslashes/colons for
        // Windows path syntax.
        if path.split('/').any(|part| matches!(part, "" | "." | "..")) {
            return Err("listing contains an invalid relative path");
        }
        let size = std::str::from_utf8(size)
            .map_err(|_| "listing size is not UTF-8")?
            .parse::<u64>()
            .map_err(|_| "listing contains an invalid file size")?;
        let is_dir = match kind {
            b"d" => true,
            b"f" | b"l" | b"b" | b"c" | b"p" | b"s" | b"D" => false,
            _ => return Err("listing contains an invalid entry type"),
        };
        entries.push((path.to_string(), size, is_dir));
    }
    Ok(entries)
}

#[allow(dead_code)] // Public library API. The CLI uses the link-aware inventory.
pub async fn remote_list_files(remote: &RemotePath) -> Result<Vec<(String, u64, bool)>, BcmrError> {
    if backend::is_sftp(&remote.ssh_target()).await? {
        return Ok(sftp_ops::inventory(remote, false, &[])
            .await?
            .into_iter()
            .filter(|entry| !entry.path.is_empty())
            .map(|entry| (entry.path, entry.size, entry.is_dir))
            .collect());
    }
    shell_listing(remote, false).await
}

async fn shell_listing(
    remote: &RemotePath,
    shallow: bool,
) -> Result<Vec<(String, u64, bool)>, BcmrError> {
    let command = format!(
        "sh -c '{}' bcmr-list '{}' {}",
        shell_escape(REMOTE_LIST_SCRIPT),
        shell_escape(&option_safe_path(&remote.path)),
        if shallow { "shallow" } else { "recursive" }
    );
    let output =
        super::ssh_cmd::capture_listing(ssh_command(&remote.ssh_target()).arg(command)).await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(BcmrError::InvalidInput(command_error_message(
            output.status,
            &stderr,
            &format!("Cannot list remote directory '{}'", remote),
        )));
    }

    parse_remote_listing(&output.stdout).map_err(|detail| {
        BcmrError::InvalidInput(format!("Invalid remote listing for '{}': {detail}", remote))
    })
}

pub async fn remote_list_shallow(
    remote: &RemotePath,
) -> Result<Vec<(String, u64, bool)>, BcmrError> {
    if backend::is_sftp(&remote.ssh_target()).await? {
        let entries = backend::session(&remote.ssh_target())
            .await?
            .lock()
            .await
            .readdir(&remote.path)
            .await?;
        return entries
            .into_iter()
            .map(|(name, attrs)| {
                Ok((
                    sftp_ops::utf8(name, "directory entry")?,
                    attrs.size.unwrap_or(0),
                    attrs.is_dir(),
                ))
            })
            .collect();
    }
    let entries = shell_listing(remote, true).await?;
    if entries.iter().any(|(name, _, _)| name.contains('/')) {
        return Err(backend::invalid("invalid nested name in shallow listing"));
    }
    Ok(entries)
}

pub async fn remote_file_hash(
    remote: &RemotePath,
    limit: Option<u64>,
) -> Result<String, BcmrError> {
    if backend::is_sftp(&remote.ssh_target()).await? {
        return sftp_ops::hash(remote, limit).await;
    }
    let cmd = match limit {
        Some(n) => format!(
            "head -c {} '{}'",
            n,
            shell_escape(&option_safe_path(&remote.path))
        ),
        None => format!("cat '{}'", shell_escape(&option_safe_path(&remote.path))),
    };

    let mut child = ssh_command(&remote.ssh_target())
        .arg(cmd)
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| BcmrError::InvalidInput("Failed to capture SSH stdout".to_string()))?;
    let stderr_task = tokio::spawn(super::ssh_cmd::drain_diagnostics(child.stderr.take()));
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0u8; 128 * 1024];
    loop {
        let n = stdout.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }

    let status = child.wait().await?;
    let stderr_buf = stderr_task.await.unwrap_or_default();
    if !status.success() {
        return Err(BcmrError::InvalidInput(command_error_message(
            status,
            &stderr_buf,
            &format!("Failed to hash remote file '{}'", remote),
        )));
    }

    Ok(hasher.finalize().to_hex().to_string())
}

fn split_tilde_prefix(path: &str) -> Option<(&str, &str)> {
    let after_tilde = path.strip_prefix('~')?;
    let (user_spec, suffix) = match after_tilde.find('/') {
        Some(idx) => (&after_tilde[..idx], &after_tilde[idx..]),
        None => (after_tilde, ""),
    };
    Some((user_spec, suffix))
}

pub async fn resolve_remote_home(ssh_target: &str, user_spec: &str) -> Result<String, BcmrError> {
    if backend::is_sftp(ssh_target).await? {
        return sftp_ops::expand_tilde(ssh_target, &format!("~{user_spec}")).await;
    }
    let probe = if user_spec.is_empty() {
        "printf '%s' \"$HOME\"".to_string()
    } else {
        if !user_spec
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(BcmrError::InvalidInput(format!(
                "remote path: refusing to expand ~{} — only alphanumeric/_/- usernames accepted",
                user_spec
            )));
        }
        format!("printf '%s' ~{}", user_spec)
    };

    let output = super::ssh_cmd::capture_metadata(ssh_command(ssh_target).arg(&probe)).await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(BcmrError::InvalidInput(command_error_message(
            output.status,
            &stderr,
            &format!("remote ~{} expansion on '{}'", user_spec, ssh_target),
        )));
    }

    // The command uses printf with no terminator. Trimming whitespace here
    // can redirect a destructive operation to a different directory.
    let home = String::from_utf8(output.stdout)
        .map_err(|_| backend::invalid("remote home directory is not valid UTF-8"))?;
    if !home.starts_with('/') || home.contains('\0') {
        return Err(BcmrError::InvalidInput(format!(
            "remote did not expand ~{} (no such user, or HOME unset)",
            user_spec
        )));
    }
    Ok(home)
}

pub async fn expand_remote_tilde(ssh_target: &str, path: &str) -> Result<String, BcmrError> {
    let Some((user_spec, suffix)) = split_tilde_prefix(path) else {
        return Ok(path.to_string());
    };
    let home = resolve_remote_home(ssh_target, user_spec).await?;
    Ok(format!("{}{}", home, suffix))
}

/// Remote destination selection must distinguish an absent path from
/// unavailable metadata. A failed probe must never change the write target.
pub async fn remote_directory_probe(remote: &RemotePath) -> Result<bool, BcmrError> {
    match stat_path(remote, true).await {
        Ok(info) => Ok(info.is_dir),
        Err(error) if backend::missing(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Best-effort compatibility helper. Use remote_directory_probe for mutations.
#[allow(dead_code)]
pub async fn remote_path_is_directory(remote: &RemotePath) -> bool {
    remote_directory_probe(remote).await.unwrap_or(false)
}

pub async fn remote_remove(
    remote: &RemotePath,
    recursive: bool,
    force: bool,
    dir_only: bool,
) -> Result<(), BcmrError> {
    remote.validate_removal()?;
    let target = remote.ssh_target();
    if backend::is_sftp(&target).await? {
        let metadata = match sftp_ops::attrs(remote, false).await {
            Ok(metadata) => metadata,
            Err(error) if force && backend::missing(&error) => return Ok(()),
            Err(error) => return Err(error),
        };
        let session = backend::session(&target).await?;
        if dir_only {
            return session.lock().await.rmdir(&remote.path).await;
        }
        if metadata.is_dir() {
            if !recursive {
                return Err(backend::invalid(
                    "remote source is a directory; use -r or -d",
                ));
            }
            for entry in sftp_ops::inventory(remote, true, &[])
                .await?
                .into_iter()
                .rev()
            {
                let selected = if entry.path.is_empty() {
                    remote.clone()
                } else {
                    remote.join(&entry.path)
                };
                if entry.is_dir {
                    session.lock().await.rmdir(&selected.path).await?;
                } else {
                    session.lock().await.remove(&selected.path).await?;
                }
            }
            return Ok(());
        }
        return session.lock().await.remove(&remote.path).await;
    }
    let escaped = shell_escape(&option_safe_path(&remote.path));
    let cmd = if dir_only {
        format!("rmdir -- '{}'", escaped)
    } else {
        let flags = match (recursive, force) {
            (true, true) => " -rf",
            (true, false) => " -r",
            (false, true) => " -f",
            (false, false) => "",
        };
        format!("rm{} -- '{}'", flags, escaped)
    };

    let output = super::ssh_cmd::capture_metadata(ssh_command(&target).arg(&cmd)).await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(BcmrError::InvalidInput(command_error_message(
            output.status,
            &stderr,
            &format!("Cannot remove remote path '{}'", remote),
        )));
    }
    Ok(())
}

pub async fn complete_remote_path(partial: &str) -> Result<Vec<String>, BcmrError> {
    let remote =
        parse_remote_path(partial).ok_or_else(|| BcmrError::invalid_remote_path(partial))?;

    let (dir, prefix) = if remote.path.ends_with('/') || remote.path == "." {
        (remote.path.clone(), String::new())
    } else if let Some(pos) = remote.path.rfind('/') {
        (
            remote.path[..=pos].to_string(),
            remote.path[pos + 1..].to_string(),
        )
    } else if remote.path.starts_with('~') {
        (format!("{}/", remote.path), String::new())
    } else {
        (".".to_string(), remote.path.clone())
    };

    let target = remote.ssh_target();
    // Resolve only the directory used for I/O. Candidates retain the user's
    // spelling (~, ~user, and relative paths), and no path is evaluated as code.
    let expanded_dir = expand_remote_tilde(&target, &dir).await?;
    let uri = partial
        .get(..6)
        .is_some_and(|s| s.eq_ignore_ascii_case("scp://"));
    let base = if dir == "." { "" } else { &dir };
    let mut candidates = Vec::new();
    let mut add = |name: &str, is_dir: bool| {
        if !name.starts_with(&prefix) {
            return;
        }
        let mut candidate = remote.clone();
        candidate.path = format!("{base}{name}{}", if is_dir { "/" } else { "" });
        let displayed = if uri {
            candidate.uri_display()
        } else {
            candidate.display()
        };
        // Shell integrations use one line per candidate. Never substitute an
        // escaped name which would select another entry when inserted.
        if !displayed.chars().any(crate::core::terminal_control) {
            candidates.push(displayed);
        }
    };

    if backend::is_sftp(&target).await? {
        let entries = backend::session(&target)
            .await?
            .lock()
            .await
            .readdir(&expanded_dir)
            .await?;
        for (name, attrs) in entries {
            if let Ok(name) = std::str::from_utf8(&name) {
                add(name, attrs.is_dir());
            }
        }
    } else {
        // A single level with NUL records on BSD and GNU find. Batch builtin
        // tests so completion does not fork a stat process for each name.
        const CANDIDATES: &str = r#"for entry do
    suffix=
    if [ ! -L "$entry" ] && [ -d "$entry" ]; then suffix=/; fi
    printf "%s%s\000" "${entry##*/}" "$suffix" || exit 1
done"#;
        let command = format!(
            "LC_ALL=C find '{}/.' ! -name . -prune -exec sh -c '{}' bcmr-complete {{}} +",
            shell_escape(&option_safe_path(&expanded_dir)),
            shell_escape(CANDIDATES),
        );
        let output = super::ssh_cmd::capture_listing(ssh_command(&target).arg(command)).await?;
        if !output.status.success() {
            return Err(BcmrError::InvalidInput(command_error_message(
                output.status,
                &String::from_utf8_lossy(&output.stderr),
                &format!("Cannot complete remote path '{}'", partial),
            )));
        }
        if !output.stdout.is_empty() && output.stdout.last() != Some(&0) {
            return Err(backend::invalid("incomplete remote completion listing"));
        }
        for raw in output
            .stdout
            .split(|&b| b == 0)
            .filter(|raw| !raw.is_empty())
        {
            let Ok(entry) = std::str::from_utf8(raw) else {
                continue;
            };
            let name = entry.strip_suffix('/').unwrap_or(entry);
            if name.is_empty() || matches!(name, "." | "..") || name.contains('/') {
                return Err(backend::invalid("invalid remote completion entry"));
            }
            add(name, entry.ends_with('/'));
        }
    }
    candidates.sort_unstable();
    Ok(candidates)
}

#[cfg(test)]
mod listing_tests {
    use super::parse_remote_listing;

    #[test]
    fn parses_relative_files_directories_and_literal_shell_characters() {
        let entries = parse_remote_listing(
            concat!(
                "nested dir\0",
                "4096\0d\0nested dir/quote'\n$(command)\\name:part\0",
                "7\0f\0"
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(
            entries,
            vec![
                ("nested dir".to_string(), 4096, true),
                (
                    "nested dir/quote'\n$(command)\\name:part".to_string(),
                    7,
                    false
                ),
            ]
        );
        assert!(parse_remote_listing(b"").unwrap().is_empty());
    }

    #[test]
    fn refuses_malformed_framing_metadata_and_unsafe_paths() {
        for raw in [
            b"literal\\0stat\\0output".as_slice(),
            b"file\0\x31\0f",
            b"file\0\x31\0",
            b"file\0no-size\0f\0",
            b"file\0\x31\0unknown\0",
            b"/absolute\0\x31\0f\0",
            b"../outside\0\x31\0f\0",
            b"nested/../outside\0\x31\0f\0",
            b"\xff\0\x31\0f\0",
        ] {
            assert!(parse_remote_listing(raw).is_err(), "accepted {raw:?}");
        }
    }
}

#[cfg(test)]
#[test]
fn bsd_dangling_symlink_is_a_leaf_only_for_directory_selection() {
    let record = b"Symbolic Link 7\n";
    assert!(parse_remote_stat(record, false).is_none());
    assert!(!parse_remote_stat(record, true).unwrap().is_dir);
    assert!(parse_remote_stat(b"Directory 0\n", true).unwrap().is_dir);
    assert!(parse_remote_stat(b"banner\nDirectory 0\n", true).is_none());
    assert!(parse_remote_stat(b"Socket 0\n", true).is_none());
}

#[cfg(test)]
mod tilde_tests {
    use super::split_tilde_prefix;

    #[test]
    fn split_handles_bare_tilde() {
        assert_eq!(split_tilde_prefix("~"), Some(("", "")));
        assert_eq!(split_tilde_prefix("~/"), Some(("", "/")));
        assert_eq!(split_tilde_prefix("~/foo"), Some(("", "/foo")));
        assert_eq!(split_tilde_prefix("~/foo/bar"), Some(("", "/foo/bar")));
    }

    #[test]
    fn split_handles_user_tilde() {
        assert_eq!(split_tilde_prefix("~alice"), Some(("alice", "")));
        assert_eq!(split_tilde_prefix("~alice/foo"), Some(("alice", "/foo")));
    }

    #[test]
    fn split_returns_none_for_non_tilde() {
        assert_eq!(split_tilde_prefix(""), None);
        assert_eq!(split_tilde_prefix("foo"), None);
        assert_eq!(split_tilde_prefix("/abs/path"), None);
        assert_eq!(split_tilde_prefix("./foo~"), None);
    }
}
