use std::sync::atomic::{AtomicBool, Ordering};
use tokio::process::Command;

use crate::core::transport::ssh::SSH_LIVENESS_ARGS;

pub(super) static SSH_COMPRESS: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
const MACOS_SUN_PATH_LIMIT: usize = 104;
#[cfg(unix)]
const OPENSSH_MUX_SUFFIX: usize = 17;

/// Control sockets grant access to an authenticated connection. A missing,
/// shared or untrusted socket directory must only cost connection reuse.
#[cfg(unix)]
fn private_control_path(temp_dir: &std::path::Path, target: &str) -> Option<String> {
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};

    if !temp_dir.is_absolute() {
        return None;
    }
    let uid = unsafe { libc::geteuid() };
    let temp = temp_dir.canonicalize().ok()?;
    let dir = temp.join(format!("bcmr-m{uid}"));
    // A previous invocation's master has already authenticated. Reusing it
    // after a config, identity or known_hosts change would skip the new
    // connection's policy. Share only between requests of this invocation.
    static SCOPE: std::sync::LazyLock<Option<[u8; 16]>> = std::sync::LazyLock::new(|| {
        use ring::rand::{SecureRandom, SystemRandom};
        let mut nonce = [0; 16];
        SystemRandom::new().fill(&mut nonce).ok()?;
        Some(nonce)
    });
    let mut scoped = blake3::Hasher::new();
    scoped.update(SCOPE.as_ref()?);
    scoped.update(&std::process::id().to_le_bytes());
    scoped.update(crate::core::ssh_options::connection_identity(target).as_bytes());
    let path = dir.join(&scoped.finalize().to_hex()[..16]);
    let text = path.to_str()?;
    // Reserve space for OpenSSH's random suffix and the terminating NUL.
    // Also avoid passing expansion tokens or quotes through ssh_config.
    if text.len() + OPENSSH_MUX_SUFFIX >= MACOS_SUN_PATH_LIMIT
        || !text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
    {
        return None;
    }
    for ancestor in temp.ancestors() {
        let meta = ancestor.symlink_metadata().ok()?;
        if !meta.is_dir()
            || (meta.uid() != uid && meta.uid() != 0)
            || (meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0)
        {
            return None;
        }
    }
    if let Err(error) = std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            return None;
        }
    }
    let meta = dir.symlink_metadata().ok()?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return None;
    }
    match path.symlink_metadata() {
        Ok(meta) if meta.file_type().is_socket() && meta.uid() == uid => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        _ => return None,
    }
    Some(text.to_owned())
}

#[cfg(not(unix))]
fn private_control_path(_: &std::path::Path, _: &str) -> Option<String> {
    None
}

fn ssh_base_args_for(
    target: &str,
    temp_dir: &std::path::Path,
    explicit_no_multiplex: bool,
) -> Vec<String> {
    let control_path = if explicit_no_multiplex {
        None
    } else {
        private_control_path(temp_dir, target)
    };
    let mut args = if let Some(control_path) = control_path {
        vec![
            "-o".into(),
            format!("ControlPath={control_path}"),
            "-o".into(),
            "ControlMaster=auto".into(),
            "-o".into(),
            "ControlPersist=15".into(),
            "-o".into(),
            "ConnectTimeout=10".into(),
        ]
    } else {
        let mut args =
            Vec::from(crate::core::transport::ssh::FRESH_SESSION_ARGS.map(str::to_owned));
        args.extend(["-o".into(), "ConnectTimeout=10".into()]);
        args
    };
    if !crate::core::ssh_options::allow_prompt() {
        args.extend(["-o".into(), "BatchMode=yes".into()]);
    }
    args.extend(SSH_LIVENESS_ARGS.map(str::to_owned));
    if SSH_COMPRESS.load(Ordering::Relaxed) {
        args.extend(["-o".into(), "Compression=yes".into()]);
    }
    args.extend(crate::core::ssh_options::extra_args(target));
    args
}

pub(super) fn ssh_base_args(target: &str) -> Vec<String> {
    ssh_base_args_for(
        target,
        &std::env::temp_dir(),
        std::env::var_os("BCMR_SSH_NO_MULTIPLEX").is_some(),
    )
}

pub(crate) fn ssh_command(target: &str) -> Command {
    let args = ssh_base_args(target);
    let mut cmd = Command::new("ssh");
    for arg in &args {
        cmd.arg(arg);
    }
    let destination = crate::core::ssh_options::destination_arg(target);
    // Parsed remotes never have option-like names. Defend direct library
    // callers constructing a RemotePath themselves as well.
    if destination.starts_with('-') {
        cmd.arg("--");
    }
    cmd.arg(destination);
    cmd
}

#[allow(dead_code)] // Used by the command binary; the core-only library omits it.
pub(crate) async fn metadata_command(
    target: &str,
    command: String,
) -> Result<Vec<u8>, crate::core::error::BcmrError> {
    let output = capture_metadata(ssh_command(target).arg(command)).await?;
    if !output.status.success() {
        return Err(crate::core::error::BcmrError::InvalidInput(
            command_error_message(
                output.status,
                &String::from_utf8_lossy(&output.stderr),
                &format!("Cannot inspect remote metadata on '{target}'"),
            ),
        ));
    }
    Ok(output.stdout)
}

pub(crate) async fn capture_metadata(
    command: &mut Command,
) -> std::io::Result<std::process::Output> {
    capture_output(command, 1024 * 1024).await
}

pub(super) async fn capture_listing(
    command: &mut Command,
) -> std::io::Result<std::process::Output> {
    capture_output(command, 64 * 1024 * 1024).await
}

/// These commands never carry file data. Put a ceiling on a misbehaving
/// peer's response, including shell startup output. Drop kills an overlong
/// command immediately, without waiting for more output or for it to exit.
async fn capture_output(
    command: &mut Command,
    limit: usize,
) -> std::io::Result<std::process::Output> {
    use tokio::io::AsyncReadExt;
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdout = child
        .stdout
        .take()
        .expect("piped SSH stdout")
        .take(limit as u64 + 1);
    let stderr = child.stderr.take();
    let mut bytes = Vec::new();
    let (_, status, diagnostics) = tokio::try_join!(
        async {
            stdout.read_to_end(&mut bytes).await?;
            if bytes.len() > limit {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("SSH response exceeds {} MiB", limit / (1024 * 1024)),
                ));
            }
            Ok(())
        },
        child.wait(),
        async { Ok(drain_diagnostics(stderr).await) }
    )?;
    Ok(std::process::Output {
        status,
        stdout: bytes,
        stderr: diagnostics.into_bytes(),
    })
}

/// Drain even after the diagnostic limit. A full stderr pipe can otherwise
/// stall a payload writer or prevent an SSH subprocess from exiting.
pub(crate) async fn drain_diagnostics(stderr: Option<tokio::process::ChildStderr>) -> String {
    use tokio::io::AsyncReadExt;
    const LIMIT: usize = 8192;
    let Some(mut pipe) = stderr else {
        return String::new();
    };
    let mut bytes = Vec::new();
    let mut buf = [0; 4096];
    while let Ok(n) = pipe.read(&mut buf).await {
        if n == 0 {
            break;
        }
        // Keep both the opening context and the final SSH diagnostic.
        // A long banner must not hide the reason a login was rejected.
        if bytes.len() + n > LIMIT {
            let excess = bytes.len() + n - LIMIT;
            bytes.drain(LIMIT / 2..LIMIT / 2 + excess);
        }
        bytes.extend_from_slice(&buf[..n]);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

pub(super) fn shell_escape(s: &str) -> String {
    s.replace('\'', "'\\''")
}

/// OpenSSH reserves exit 255 for connection failures. A remote utility
/// can also report permission denied after a successful login.
pub(super) fn command_error_message(
    status: std::process::ExitStatus,
    stderr: &str,
    context: &str,
) -> String {
    if status.code() == Some(255) {
        return ssh_error_message(stderr, context);
    }
    let detail = stderr.trim();
    if detail.is_empty() {
        format!("{context}: remote command failed ({status})")
    } else {
        format!("{context}: {detail}")
    }
}

pub(crate) fn ssh_error_message(stderr: &str, context: &str) -> String {
    let stderr_lower = stderr.to_lowercase();
    if crate::core::ssh_options::host_key_failed(&stderr_lower) {
        format!("{context}: SSH host key verification failed. Verify the server identity and trusted host keys before retrying.")
    } else if stderr_lower.contains("session open refused")
        || stderr_lower.contains("mux_client_request_session")
    {
        format!(
            "{}: SSH session open refused — the host's MaxSessions limit \
             (default 10) is exhausted by parallel bcmr processes. \
             Use `bcmr copy --to host:a --to host:b ... /src` for fan-out \
             from a single process (one TCP connection, server-side limits \
             apply once), or raise sshd's MaxSessions on the remote",
            context
        )
    } else if stderr_lower.contains("connection refused") {
        format!(
            "{}: SSH connection refused (is sshd running on the host?)",
            context
        )
    } else if stderr_lower.contains("no route to host")
        || stderr_lower.contains("network is unreachable")
    {
        format!("{}: host unreachable (check network connectivity)", context)
    } else if stderr_lower.contains("permission denied") {
        format!(
            "{}: SSH authentication failed (check credentials/keys)",
            context
        )
    } else if stderr_lower.contains("could not resolve")
        || stderr_lower.contains("name or service not known")
    {
        format!("{}: unknown host (check hostname)", context)
    } else if stderr_lower.contains("no such file") || stderr_lower.contains("not a regular file") {
        format!("{}: remote file not found", context)
    } else if stderr_lower.contains("timed out") || stderr_lower.contains("connection timed out") {
        format!("{}: SSH connection timed out", context)
    } else {
        format!("{}: {}", context, stderr.trim())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn private_control_path_is_short_and_separates_connections() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let path = |target| private_control_path(tmp.path(), target).unwrap();
        assert_ne!(path("user@host"), path("user:host"));
        assert_ne!(path("a@b"), path("a:b"));
        assert_ne!(path("a@b"), path("a/b"));
        let socket = path("verylonguser_name@subdomain.example.com");
        assert!(socket.len() + OPENSSH_MUX_SUFFIX < MACOS_SUN_PATH_LIMIT);
        let parent = std::path::Path::new(&socket).parent().unwrap();
        assert_eq!(
            parent.metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert_eq!(path("verylonguser_name@subdomain.example.com"), socket);
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_mux_directory_or_socket_falls_back_without_repairing_it() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let socket = private_control_path(tmp.path(), "host").unwrap();
        let parent = std::path::Path::new(&socket).parent().unwrap();
        let disabled = || {
            ssh_base_args_for("host", tmp.path(), false)
                .iter()
                .any(|arg| arg == "ControlPath=none")
        };
        std::fs::write(&socket, "unrelated").unwrap();
        assert!(disabled());
        assert_eq!(std::fs::read_to_string(&socket).unwrap(), "unrelated");
        std::fs::remove_file(&socket).unwrap();
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(disabled());
        std::fs::remove_dir(parent).unwrap();
        symlink(tmp.path(), parent).unwrap();
        assert!(disabled());
        assert!(parent.is_symlink());
    }

    #[test]
    fn overlong_external_temp_path_disables_multiplexing() {
        let long_external_temp = std::path::Path::new(
            "/Volumes/External Drive/Developments/bcmr/remote-live-tests/very-long-run-name/tmp",
        );

        let args = ssh_base_args_for("host", long_external_temp, false);

        assert!(
            args.windows(2)
                .any(|pair| pair == ["-o", "ControlMaster=no"]),
            "an overlong external TMPDIR must fall back to non-multiplexed SSH"
        );
    }

    #[test]
    fn legacy_ssh_has_bounded_liveness_detection_with_and_without_mux() {
        let temp = tempfile::tempdir().unwrap();
        for explicit_no_multiplex in [false, true] {
            let args = ssh_base_args_for("host", temp.path(), explicit_no_multiplex);
            assert!(
                args.windows(2)
                    .any(|pair| pair == ["-o", "ServerAliveInterval=15"]),
                "legacy transport must probe a silent SSH connection"
            );
            assert!(
                args.windows(2)
                    .any(|pair| pair == ["-o", "ServerAliveCountMax=20"]),
                "legacy transport must eventually close an unresponsive SSH connection"
            );
        }
    }
}
