//! Invocation backend preference and per-connection capability discovery.
use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::sync::{Mutex, OnceCell};

use crate::core::error::BcmrError;
use crate::core::sftp::SftpClient;

static PREFERENCE: AtomicU8 = AtomicU8::new(0);
type Session = Arc<Mutex<SftpClient>>;
type Cache<T> = OnceLock<Mutex<HashMap<String, Arc<T>>>>;
static SESSIONS: Cache<Mutex<Option<Session>>> = OnceLock::new();
static DISCOVERY: Cache<OnceCell<bool>> = OnceLock::new();

/// Never hold the map lock while a host is handshaking or transferring.
async fn entry<T: Default>(cache: &Cache<T>, target: &str) -> Arc<T> {
    let mut entries = cache.get_or_init(Default::default).lock().await;
    Arc::clone(entries.entry(target.to_owned()).or_default())
}

#[allow(dead_code)] // CLI reports automatic SFTP selection in the result.
pub(crate) fn automatic() -> bool {
    PREFERENCE.load(Ordering::Relaxed) == 0
}

pub(super) fn forced_ssh() -> bool {
    PREFERENCE.load(Ordering::Relaxed) == 1
}

pub fn configure(preference: &str) {
    PREFERENCE.store(
        match preference {
            "ssh" => 1,
            "sftp" => 2,
            _ => 0,
        },
        Ordering::Relaxed,
    );
}

pub async fn session(target: &str) -> Result<Session, BcmrError> {
    let slot = entry(&SESSIONS, target).await;
    let mut cached = slot.lock().await;
    if let Some(session) = cached.as_ref() {
        if session.lock().await.is_usable() {
            return Ok(Arc::clone(session));
        }
    }
    let session = Arc::new(Mutex::new(SftpClient::connect(target).await?));
    *cached = Some(Arc::clone(&session));
    Ok(session)
}

/// Drop cached sessions after a failed composite operation. In particular,
/// abandoning a source reader must close its server-side handle, even when
/// cancellation happened between two protocol requests.
#[allow(dead_code)] // Used by the command binary composite transfer engine.
pub(crate) async fn forget(target: &str) {
    SESSIONS
        .get_or_init(Default::default)
        .lock()
        .await
        .remove(target);
}

/// Discover once, before source expansion as well as before payload planning.
/// A real subsystem handshake must succeed before classifying an exec failure
/// as SFTP-only; authentication and network errors remain visible.
pub async fn is_sftp(target: &str) -> Result<bool, BcmrError> {
    match PREFERENCE.load(Ordering::Relaxed) {
        1 => return Ok(false),
        2 => return Ok(true),
        _ => {}
    }
    let slot = entry(&DISCOVERY, target).await;
    slot.get_or_try_init(|| discover(target)).await.copied()
}

async fn discover(target: &str) -> Result<bool, BcmrError> {
    let probe = super::ssh_cmd::capture_metadata(
        super::ssh_cmd::ssh_command(target).arg("printf BCMR_EXEC_AVAILABLE"),
    )
    .await?;
    let use_sftp = !(probe.status.success() && probe.stdout == b"BCMR_EXEC_AVAILABLE");
    if use_sftp {
        // Some SFTP-only services explicitly refuse the exec channel and
        // ssh exits 255. A transport or identity failure with the same code
        // must not trigger another login or an implicit backend switch.
        if !can_probe_subsystem(probe.status.code(), &probe.stderr) {
            return Err(invalid(super::ssh_cmd::ssh_error_message(
                &String::from_utf8_lossy(&probe.stderr),
                &format!("Cannot connect to '{target}'"),
            )));
        }
        if let Err(error) = session(target).await {
            if probe.status.code() == Some(255) {
                return Err(invalid(super::ssh_cmd::ssh_error_message(
                    &String::from_utf8_lossy(&probe.stderr),
                    &format!("Cannot connect to '{target}'"),
                )));
            }
            return Err(invalid(format!(
                "SSH execution unavailable on '{target}' ({}); SFTP handshake also failed: {error}",
                String::from_utf8_lossy(&probe.stderr).trim()
            )));
        }
    }
    Ok(use_sftp)
}

fn can_probe_subsystem(status: Option<i32>, stderr: &[u8]) -> bool {
    let detail = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    if status.is_none() || crate::core::ssh_options::host_key_failed(&detail) {
        return false;
    }
    status != Some(255)
        || detail.contains("exec request failed on channel")
        || detail.contains("sftp connections only")
        || detail.contains("only supports sftp")
}

pub(crate) fn invalid(message: impl Into<String>) -> BcmrError {
    BcmrError::InvalidInput(message.into())
}

pub(crate) fn missing(error: &BcmrError) -> bool {
    matches!(error, BcmrError::Io(error) if error.kind() == std::io::ErrorKind::NotFound)
}
