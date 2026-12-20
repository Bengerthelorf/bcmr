//! Sticky cancellation for one CLI invocation, including post-copy cleanup.
//!
//! Install once before operation I/O and retain the guard until all move-source
//! cleanup has completed. Critical namespace mutations must finish or recover;
//! only read-only validation may be dropped by `read_only`.

use crate::core::error::BcmrError;
use std::future::Future;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::LazyLock;

static EXIT_CODE: AtomicU8 = AtomicU8::new(0);
static RECOVERING: AtomicUsize = AtomicUsize::new(0);
static NOTIFY: LazyLock<tokio::sync::Notify> = LazyLock::new(tokio::sync::Notify::new);

#[must_use = "retain the interrupt guard through all operation and source cleanup phases"]
pub struct InterruptGuard(tokio::task::JoinHandle<()>);

impl Drop for InterruptGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub fn request() {
    request_exit(130);
}

fn request_exit(code: u8) {
    if EXIT_CODE
        .compare_exchange(0, code, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        NOTIFY.notify_waiters();
    }
}

pub fn exit_code() -> u8 {
    match EXIT_CODE.load(Ordering::SeqCst) {
        0 => 130,
        code => code,
    }
}

// A signal handler must not exit between quarantine and restoration. Both
// sides publish their intent before checking the other side's flag.
pub(crate) struct RecoveryGuard;

impl Drop for RecoveryGuard {
    fn drop(&mut self) {
        RECOVERING.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(crate) fn protect_cleanup() -> Result<RecoveryGuard, BcmrError> {
    RECOVERING.fetch_add(1, Ordering::SeqCst);
    let guard = RecoveryGuard;
    check()?;
    Ok(guard)
}

pub fn cleanup_in_progress() -> bool {
    RECOVERING.load(Ordering::SeqCst) != 0
}

pub(crate) fn error() -> BcmrError {
    BcmrError::Io(std::io::Error::new(
        std::io::ErrorKind::Interrupted,
        "operation interrupted",
    ))
}

pub fn check() -> Result<(), BcmrError> {
    if EXIT_CODE.load(Ordering::SeqCst) != 0 {
        Err(error())
    } else {
        Ok(())
    }
}

pub async fn cancelled() {
    loop {
        let notified = NOTIFY.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if EXIT_CODE.load(Ordering::SeqCst) != 0 {
            return;
        }
        notified.await;
    }
}

/// Register the OS listener before returning, rather than leaving a race until
/// the spawned task receives its first poll. The caller keeps this guard for
/// the whole command, through every destination and captured source cleanup.
#[cfg(unix)]
pub async fn install() -> std::io::Result<InterruptGuard> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(InterruptGuard(tokio::spawn(async move {
        tokio::select! {
            Some(()) = interrupt.recv() => request(),
            Some(()) = terminate.recv() => request_exit(143),
            else => {}
        }
    })))
}

#[cfg(not(unix))]
pub async fn install() -> std::io::Result<InterruptGuard> {
    let mut signal = Box::pin(tokio::signal::ctrl_c());
    let received = std::future::poll_fn(|context| {
        std::task::Poll::Ready(match signal.as_mut().poll(context) {
            std::task::Poll::Ready(Ok(())) => {
                request();
                Ok(true)
            }
            std::task::Poll::Ready(Err(error)) => Err(error),
            std::task::Poll::Pending => Ok(false),
        })
    })
    .await?;
    Ok(InterruptGuard(tokio::spawn(async move {
        if !received && signal.await.is_ok() {
            request();
        }
    })))
}

/// Cancel read-only validation before a mutation starts. Do not use this for
/// rename/unlink/quarantine futures, which must complete their recovery logic.
pub async fn read_only<T>(
    operation: impl Future<Output = Result<T, BcmrError>>,
) -> Result<T, BcmrError> {
    check()?;
    tokio::select! {
        biased;
        _ = cancelled() => Err(error()),
        result = operation => {
            check()?;
            result
        }
    }
}
