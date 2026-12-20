#[cfg(unix)]
use signal_hook::{
    consts::signal::{SIGCONT, SIGTSTP},
    iterator::Signals,
};
#[cfg(unix)]
use std::thread;

#[cfg(unix)]
pub(super) struct SuspendHandler {
    handle: signal_hook::iterator::Handle,
    worker: Option<thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl Drop for SuspendHandler {
    fn drop(&mut self) {
        self.handle.close();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(unix)]
impl SuspendHandler {
    pub(super) fn install(mut pause: impl FnMut(bool) + Send + 'static) -> std::io::Result<Self> {
        let mut signals = Signals::new([SIGTSTP, SIGCONT])?;
        let handle = signals.handle();
        let worker = thread::Builder::new()
            .name("bcmr-inline-suspend".into())
            .spawn(move || {
                for signal in signals.forever() {
                    match signal {
                        SIGTSTP => {
                            pause(true);
                            unsafe {
                                libc::raise(libc::SIGSTOP);
                            }
                        }
                        SIGCONT => pause(false),
                        _ => {}
                    }
                }
            })?;
        Ok(Self {
            handle,
            worker: Some(worker),
        })
    }
}
