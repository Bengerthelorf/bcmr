use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::core::error::BcmrError;

pub const FRESH_SESSION_ARGS: [&str; 4] = ["-o", "ControlMaster=no", "-o", "ControlPath=none"];

pub(crate) const SSH_LIVENESS_ARGS: [&str; 4] = [
    "-o",
    "ServerAliveInterval=15",
    "-o",
    "ServerAliveCountMax=20",
];

pub struct SshSpawn {
    pub child: Child,
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
}

#[allow(dead_code)] // Public raw transport API. Serve clients use handshake below.
pub async fn spawn_remote(ssh_target: &str) -> Result<SshSpawn, BcmrError> {
    crate::core::ssh_options::validate_target(ssh_target)?;
    let stderr = if crate::core::ssh_options::debug_stderr() {
        std::process::Stdio::inherit()
    } else {
        std::process::Stdio::null()
    };
    spawn(&remote_args(ssh_target), stderr)
}

/// A fresh serve connection authenticates independently of the earlier exec
/// probe. An EOF can mean either a missing binary or an SSH identity failure.
/// Drain stderr concurrently, retaining only bounded diagnostics on failure.
pub(crate) async fn handshake<T, F>(
    target: &str,
    start: impl FnOnce(SshSpawn) -> F,
) -> Result<T, BcmrError>
where
    F: std::future::Future<Output = Result<T, BcmrError>>,
{
    use std::time::Duration;
    use tokio::time::timeout;
    crate::core::ssh_options::validate_target(target)?;
    let mut session = spawn(&remote_args(target), std::process::Stdio::piped())?;
    let stderr = session.child.stderr.take();
    let diagnostics = tokio::spawn(async move {
        let detail = crate::core::remote::drain_diagnostics(stderr).await;
        if crate::core::ssh_options::debug_stderr() && !detail.is_empty() {
            use std::io::Write;
            let safe = detail
                .trim_end()
                .chars()
                .map(|c| {
                    if crate::core::terminal_control(c) {
                        ' '
                    } else {
                        c
                    }
                })
                .collect::<String>();
            let _ = writeln!(std::io::stderr(), "ssh: {safe}");
        }
        detail
    });
    let error = match timeout(Duration::from_secs(30), start(session)).await {
        Ok(Ok(client)) => return Ok(client), // Keep draining for the lifetime of the child.
        Ok(Err(error)) => error,
        Err(_) => BcmrError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "serve handshake timed out",
        )),
    };
    Err(diagnose_failure(error, diagnostics, crate::core::ssh_options::allow_prompt()).await)
}

pub(crate) async fn diagnose_failure(
    error: BcmrError,
    mut diagnostics: tokio::task::JoinHandle<String>,
    can_prompt: bool,
) -> BcmrError {
    use std::time::Duration;
    use tokio::time::timeout;
    if matches!(error, BcmrError::Cancelled)
        || matches!(&error, BcmrError::Io(cause) if cause.kind() == std::io::ErrorKind::Interrupted)
    {
        diagnostics.abort();
        return error;
    }
    // The child has been dropped. An inherited stderr descriptor held open
    // by a remote helper must not hang the caller.
    let detail = match timeout(Duration::from_millis(500), &mut diagnostics).await {
        Ok(Ok(detail)) => detail.to_ascii_lowercase(),
        _ => {
            diagnostics.abort();
            return error;
        }
    };
    if crate::core::ssh_options::host_key_failed(&detail) {
        return BcmrError::SshHostKeyVerificationFailed;
    }
    // An interactive command may have authenticated by password on the main
    // session. A BatchMode-only serve probe cannot repeat that login.
    if !can_prompt
        && (detail.contains("permission denied (")
            || detail.contains("authentication failed")
            || detail.contains("too many authentication failures"))
    {
        return BcmrError::SshAuthenticationFailed;
    }
    error
}

fn remote_args(ssh_target: &str) -> Vec<String> {
    let mut args = vec![
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ConnectTimeout=10".into(),
    ];
    args.extend(FRESH_SESSION_ARGS.map(str::to_owned));
    args.extend(SSH_LIVENESS_ARGS.map(str::to_owned));
    args.extend(crate::core::ssh_options::extra_args(ssh_target));
    args.extend([
        crate::core::ssh_options::destination_arg(ssh_target),
        "bcmr".into(),
        "serve".into(),
        // SSH already authenticates the account. Match its filesystem access,
        // including mounted volumes and links outside the login directory.
        "--root".into(),
        "/".into(),
    ]);
    args
}

#[cfg(any(test, feature = "test-support"))]
#[allow(dead_code)]
pub async fn spawn_local(bcmr_path: &std::path::Path) -> Result<SshSpawn, BcmrError> {
    let child = Command::new(bcmr_path)
        .args(["serve", "--root", "/"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    take_pipes(child)
}

fn spawn(args: &[String], stderr_dest: std::process::Stdio) -> Result<SshSpawn, BcmrError> {
    let mut command = Command::new("ssh");
    #[cfg(unix)]
    command.process_group(0);
    let child = command
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(stderr_dest)
        .kill_on_drop(true)
        .spawn()?;
    take_pipes(child)
}

fn take_pipes(mut child: Child) -> Result<SshSpawn, BcmrError> {
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| BcmrError::InvalidInput("failed to open child stdin".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| BcmrError::InvalidInput("failed to open child stdout".into()))?;
    Ok(SshSpawn {
        child,
        stdin,
        stdout,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_serve_ssh_has_bounded_liveness_detection() {
        let args = remote_args("host");

        assert!(
            args.windows(2)
                .any(|pair| pair == ["-o", "ControlMaster=no"]),
            "serve pool members must use independent TCP connections"
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-o", "ControlPath=none"]),
            "serve pool members must not join a configured multiplex socket"
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-o", "ServerAliveInterval=15"]),
            "serve transport must probe a silent SSH connection"
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-o", "ServerAliveCountMax=20"]),
            "serve transport must eventually close an unresponsive SSH connection"
        );
    }
}
