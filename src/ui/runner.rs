use crate::ui::progress::{self, ProgressRenderer};

use anyhow::Result;
use parking_lot::Mutex;
use std::ops::Deref;
use std::sync::Arc;
use tokio::time::Duration;

#[derive(Clone)]
pub struct ProgressHandle {
    inner: Arc<Mutex<Box<dyn ProgressRenderer>>>,
}

#[derive(Clone)]
pub(crate) enum FileProgress {
    Silent,
    Totals(ProgressHandle),
    Tracked(Arc<ActiveWorker>),
}

pub(crate) struct ActiveWorker {
    handle: ProgressHandle,
    slot: usize,
}

impl Drop for ActiveWorker {
    fn drop(&mut self) {
        self.handle.finish_worker(self.slot);
    }
}

impl FileProgress {
    pub(crate) fn advance(&self, delta: u64, skipped: bool) {
        match self {
            Self::Silent => {}
            Self::Totals(handle) if skipped => handle.inc_skipped(delta),
            Self::Totals(handle) => handle.inc_current(delta),
            Self::Tracked(worker) => worker.handle.advance_worker(worker.slot, delta, skipped),
        }
    }

    pub(crate) fn verifying(&self) -> Option<VerificationGuard> {
        let Self::Tracked(worker) = self else {
            return None;
        };
        worker.handle.verifying_worker(worker.slot);
        Some(VerificationGuard(worker.handle.clone(), Some(worker.slot)))
    }
}

pub(crate) struct VerificationGuard(ProgressHandle, Option<usize>);

impl Drop for VerificationGuard {
    fn drop(&mut self) {
        self.0.with(|renderer| {
            if let Some(data) = renderer.data_mut() {
                if let Some(slot) = self.1 {
                    if let Some(worker) = data.workers.get_mut(slot) {
                        worker.verifying = false;
                    }
                } else {
                    data.verifying = data.verifying.saturating_sub(1);
                }
            }
        });
    }
}

pub(crate) fn worker_name(path: &std::path::Path) -> String {
    let file = path.file_name().unwrap_or_default().to_string_lossy();
    match path.parent().and_then(std::path::Path::file_name) {
        Some(parent) => format!("{}/{file}", parent.to_string_lossy()),
        None => file.into_owned(),
    }
}

impl ProgressHandle {
    fn new(renderer: Box<dyn ProgressRenderer>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(renderer)),
        }
    }

    pub fn silent() -> Self {
        Self::new(Box::new(progress::SilentProgress))
    }

    pub(crate) fn file_progress(&self, path: &std::path::Path, size: u64) -> FileProgress {
        self.with(|renderer| {
            let track = renderer.needs_tick();
            let Some(data) = renderer.data_mut() else {
                return FileProgress::Silent;
            };
            if !track {
                return FileProgress::Totals(self.clone());
            }
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            data.set_file(&name, size, 0);
            let slot = data.start_worker(&worker_name(path), size);
            FileProgress::Tracked(Arc::new(ActiveWorker {
                handle: self.clone(),
                slot,
            }))
        })
    }

    pub fn start_worker(&self, slot: usize, path: &std::path::Path, size: u64) {
        self.with(|renderer| {
            if renderer.needs_tick() {
                if let Some(data) = renderer.data_mut() {
                    data.set_file(
                        &path.file_name().unwrap_or_default().to_string_lossy(),
                        size,
                        0,
                    );
                    data.update_worker(slot, &worker_name(path), size, 0);
                }
            }
        });
    }

    pub fn advance_worker(&self, slot: usize, delta: u64, skipped: bool) {
        self.with(|renderer| {
            if let Some(data) = renderer.data_mut() {
                data.advance_worker(slot, delta, skipped);
            }
        });
    }

    pub fn verifying_download(&self, slot: usize, path: &std::path::Path, size: u64) {
        self.with(|renderer| {
            if renderer.needs_tick() {
                if let Some(data) = renderer.data_mut() {
                    data.verify_download(slot, &worker_name(path), size);
                }
            }
        });
    }

    fn verifying_worker(&self, slot: usize) {
        self.with(|renderer| {
            if let Some(worker) = renderer
                .data_mut()
                .and_then(|data| data.workers.get_mut(slot))
            {
                worker.verifying = true;
            }
        });
    }

    pub(crate) fn verifying(&self) -> VerificationGuard {
        self.with(|renderer| {
            if let Some(data) = renderer.data_mut() {
                data.verifying += 1;
            }
        });
        VerificationGuard(self.clone(), None)
    }

    pub fn record_completed_file(&self, path: &std::path::Path, size: u64, published: bool) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        self.with(|renderer| {
            if let Some(data) = renderer.data_mut() {
                data.set_file(&name, size, size);
            }
            if published {
                renderer.inc_items_processed();
            }
        });
    }

    pub fn inc_current(&self, n: u64) {
        self.inner.lock().inc_current(n);
    }

    pub fn inc_skipped(&self, n: u64) {
        self.inner.lock().inc_skipped(n);
    }

    pub fn inc_reflink(&self, bytes: u64) {
        self.inner.lock().inc_reflink(bytes);
    }

    pub fn inc_renamed(&self, bytes: u64) {
        self.with(|renderer| {
            renderer.inc_current(bytes);
            if let Some(data) = renderer.data_mut() {
                data.renamed_bytes = data.renamed_bytes.saturating_add(bytes);
                data.renames += 1;
            }
        });
    }

    pub fn set_current_file(&self, name: &str, size: u64) {
        self.inner.lock().set_current_file(name, size);
    }

    pub fn finish_worker(&self, slot: usize) {
        self.inner.lock().finish_worker(slot);
    }

    pub fn set_total_items(&self, total: usize) {
        self.inner.lock().set_total_items(total);
    }

    pub fn includes_links(&self) {
        self.with(|renderer| {
            if let Some(data) = renderer.data_mut() {
                data.files_only = false;
            }
        });
    }

    pub fn inc_items_processed(&self) {
        self.inner.lock().inc_items_processed();
    }

    pub fn set_total_bytes(&self, total: u64) {
        self.inner.lock().set_total_bytes(total);
    }

    pub fn set_scanning(&self, scanning: bool) {
        self.inner.lock().set_scanning(scanning);
    }

    pub fn set_files_found(&self, count: u64) {
        self.inner.lock().set_files_found(count);
    }

    pub fn set_operation_type(&self, operation: &str) {
        self.inner.lock().set_operation_type(operation);
    }

    pub fn set_verify_mode(&self, on: bool) {
        self.inner.lock().set_verify_mode(on);
    }

    pub fn set_parallel_mode(&self, worker_count: usize) {
        self.inner.lock().set_parallel_mode(worker_count);
    }

    pub(super) fn tick(&self) {
        self.inner.lock().tick();
    }

    pub(super) fn finish(&self) -> std::io::Result<()> {
        self.inner.lock().finish()
    }

    pub(super) fn finish_err(&self, msg: &str) -> std::io::Result<()> {
        self.inner.lock().finish_err(msg)
    }

    pub fn with<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut dyn ProgressRenderer) -> R,
    {
        f(&mut **self.inner.lock())
    }
}

pub struct ProgressRunner {
    handle: ProgressHandle,
    ticker_handle: Option<tokio::task::JoinHandle<()>>,
    signal_handle: Option<tokio::task::JoinHandle<()>>,
}

impl ProgressRunner {
    pub fn waiting(label: &'static str) -> Option<Self> {
        crate::ui::operation::live().then(|| {
            Self::start(
                Box::new(crate::ui::inline::InlineProgress::waiting(label)),
                None,
            )
        })
    }

    pub fn new(
        total_size: u64,
        mode: crate::cli::ProgressMode,
        silent: bool,
        json: bool,
        on_interrupt: fn(),
    ) -> std::io::Result<Self> {
        Self::build(total_size, mode, silent, json, Some(on_interrupt))
    }

    /// Keep progress rendering while the caller owns asynchronous interrupt
    /// handling and cleanup.
    pub fn new_without_signal_handler(
        total_size: u64,
        mode: crate::cli::ProgressMode,
        silent: bool,
        json: bool,
    ) -> std::io::Result<Self> {
        Self::build(total_size, mode, silent, json, None)
    }

    fn build(
        total_size: u64,
        mode: crate::cli::ProgressMode,
        silent: bool,
        json: bool,
        on_interrupt: Option<fn()>,
    ) -> std::io::Result<Self> {
        let renderer = progress::create_renderer(total_size, mode, silent, json)?;
        Ok(Self::start(renderer, on_interrupt))
    }

    fn start(renderer: Box<dyn ProgressRenderer>, on_interrupt: Option<fn()>) -> Self {
        let needs_tick = renderer.needs_tick();
        let handle = ProgressHandle::new(renderer);

        let ticker = handle.clone();
        let ticker_handle = needs_tick.then(|| {
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_millis(100));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    interval.tick().await;
                    ticker.tick();
                }
            })
        });

        let signal_handle = on_interrupt.map(|on_interrupt| {
            let signal = handle.clone();
            tokio::spawn(async move {
                crate::core::interrupt::cancelled().await;
                if crate::core::interrupt::cleanup_in_progress() {
                    return;
                }
                on_interrupt();
                let _ = signal.finish_err("interrupted");
                let error = anyhow::Error::from(crate::core::error::BcmrError::Cancelled);
                let _ = crate::ui::operation::finish_operation(Some(&error));
                std::process::exit(crate::core::interrupt::exit_code().into());
            })
        });

        Self {
            handle,
            ticker_handle,
            signal_handle,
        }
    }

    pub fn handle(&self) -> ProgressHandle {
        self.handle.clone()
    }

    pub fn inc_callback(&self) -> impl Fn(u64) + Send + Sync + Clone + 'static {
        let h = self.handle.clone();
        move |n| h.inc_current(n)
    }

    pub fn skip_callback(&self) -> impl Fn(u64) + Send + Sync + Clone + 'static {
        let h = self.handle.clone();
        move |n| h.inc_skipped(n)
    }

    pub fn file_callback(&self) -> impl Fn(&str, u64) + Send + Sync + Clone + 'static {
        let h = self.handle.clone();
        move |name, size| h.set_current_file(name, size)
    }

    fn stop_tasks(&mut self) {
        if let Some(ticker) = self.ticker_handle.take() {
            ticker.abort();
        }
        if let Some(signal) = self.signal_handle.take() {
            signal.abort();
        }
    }

    pub fn finish_ok(mut self) -> Result<()> {
        self.stop_tasks();
        self.handle.finish()?;
        Ok(())
    }

    pub fn finish_err(self, error: anyhow::Error) -> Result<()> {
        self.finish_with_error(&error.to_string());
        Err(error)
    }

    pub fn finish_with_error(mut self, msg: &str) {
        self.stop_tasks();
        let _ = self.handle.finish_err(msg);
    }
}

impl Deref for ProgressRunner {
    type Target = ProgressHandle;

    fn deref(&self) -> &ProgressHandle {
        &self.handle
    }
}

impl Drop for ProgressRunner {
    fn drop(&mut self) {
        self.stop_tasks();
        // Also account for an early ? return from a remote operation.
        self.handle.with(|renderer| renderer.abandon());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A real SIGINT must run in a subprocess: the regression calls exit(130),
    // so testing it inside the parent test runner would kill unrelated tests.
    #[cfg(unix)]
    #[test]
    fn finished_runners_do_not_handle_future_interrupts() {
        const CASE: &str = "BCMR_TEST_FINISHED_RUNNER_SIGNAL";
        if let Ok(case) = std::env::var(CASE) {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let runner = if case == "without_signal" {
                    ProgressRunner::new_without_signal_handler(
                        0,
                        crate::cli::ProgressMode::Off,
                        true,
                        false,
                    )
                } else {
                    ProgressRunner::new(0, crate::cli::ProgressMode::Off, true, false, || {})
                }
                .unwrap();
                // Let the signal task register its listener before finishing.
                tokio::task::yield_now().await;
                let held_runner = match case.as_str() {
                    "ok" => {
                        runner.finish_ok().unwrap();
                        None
                    }
                    "err" => {
                        assert!(runner
                            .finish_err(anyhow::anyhow!("expected error"))
                            .is_err());
                        None
                    }
                    "error" => {
                        runner.finish_with_error("expected error");
                        None
                    }
                    "drop" => {
                        drop(runner);
                        None
                    }
                    "without_signal" => Some(runner),
                    _ => panic!("unknown lifecycle case"),
                };
                let mut later_operation =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                        .unwrap();
                assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
                tokio::time::timeout(Duration::from_secs(2), later_operation.recv())
                    .await
                    .unwrap()
                    .expect("the later operation must receive SIGINT");
                // A detached old handler would be scheduled by that SIGINT.
                tokio::time::sleep(Duration::from_millis(10)).await;
                drop(held_runner);
            });
            println!("later SIGINT handled by operation ({case})");
            return;
        }

        let (_, module) = module_path!().split_once("::").unwrap();
        let test_name = format!("{module}::finished_runners_do_not_handle_future_interrupts");
        for case in ["ok", "err", "error", "drop", "without_signal"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &test_name, "--nocapture"])
                .env(CASE, case)
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout)
                        .contains(&format!("later SIGINT handled by operation ({case})")),
                "finished runner ({case}) intercepted a later SIGINT: {:?}\n{}\n{}",
                output.status.code(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}
