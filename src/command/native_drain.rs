//! A single Windows service worker can overlap its next decoder with the
//! previous SVT drain. The old job stays in the scheduler until cleanup.
use std::{
    fmt, fs, io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
    path::{Path, PathBuf},
    ptr,
    sync::{Arc, Mutex, OnceLock, mpsc},
    thread::{self, JoinHandle},
    time::Duration,
};

struct Event(OwnedHandle);

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateEventW(
        attributes: *const (),
        manual: i32,
        initial: i32,
        name: *const u16,
    ) -> RawHandle;
    fn SetEvent(event: RawHandle) -> i32;
    fn ResetEvent(event: RawHandle) -> i32;
    fn WaitForMultipleObjects(count: u32, handles: *const RawHandle, all: i32, timeout: u32)
    -> u32;
    fn WaitForSingleObject(handle: RawHandle, timeout: u32) -> u32;
}

impl Event {
    fn new(initial: bool) -> io::Result<Self> {
        let handle = unsafe { CreateEventW(ptr::null(), 1, initial.into(), ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // CreateEventW transferred ownership of this handle.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(handle) }))
    }

    fn set(&self) {
        assert_ne!(unsafe { SetEvent(self.0.as_raw_handle()) }, 0);
    }

    fn reset(&self) {
        assert_ne!(unsafe { ResetEvent(self.0.as_raw_handle()) }, 0);
    }

    fn is_set(&self) -> bool {
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) == 0 }
    }

    /// Prefer the first handle if both are signalled. Both owners outlive the wait.
    fn wait_or(&self, other: &impl AsRawHandle) -> io::Result<bool> {
        let handles = [self.0.as_raw_handle(), other.as_raw_handle()];
        match unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, u32::MAX) } {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

pub(super) struct NativeTail {
    pub encoder: Option<JoinHandle<anyhow::Result<()>>>,
    pub temporary: PathBuf,
    #[cfg(test)]
    pub before_remove: Option<testing::Gate>,
}

#[derive(Clone, Debug)]
pub(super) struct CleanupFailure {
    pub key: PathBuf,
    temporary: PathBuf,
    reason: String,
}

impl fmt::Display for CleanupFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cannot remove {}: {}",
            self.temporary.display(),
            self.reason
        )
    }
}

impl std::error::Error for CleanupFailure {}

impl CleanupFailure {
    fn temporary_removed(&self) -> bool {
        fs::symlink_metadata(&self.temporary).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    }
}

fn clean(key: &Path, tail: NativeTail) -> Option<CleanupFailure> {
    if let Some(encoder) = tail.encoder {
        let _ = encoder.join();
    }
    #[cfg(test)]
    if let Some(gate) = tail.before_remove {
        gate.wait();
    }
    let mut delay = Duration::from_millis(10);
    loop {
        match fs::remove_file(&tail.temporary) {
            Ok(()) => return None,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
            // ERROR_SHARING_VIOLATION / ERROR_LOCK_VIOLATION.
            Err(e) if matches!(e.raw_os_error(), Some(32 | 33)) => {
                if delay == Duration::from_millis(10) {
                    eprintln!(
                        "[serve] Waiting to remove {}: {e}",
                        tail.temporary.display()
                    );
                }
                thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_secs(1));
            }
            Err(e) => {
                let fault = CleanupFailure {
                    key: key.to_owned(),
                    temporary: tail.temporary,
                    reason: e.to_string(),
                };
                eprintln!("[serve] {fault}");
                return Some(fault);
            }
        }
    }
}

pub(super) struct NativeDrain {
    cleanup: Arc<Cleanup>,
    cancelled: Event,
    jobs: mpsc::SyncSender<CleanupTask>,
}

pub(super) type FailureGeneration = Arc<OnceLock<CleanupFailure>>;

enum CleanupTask {
    Finish(PathBuf, NativeTail),
    Probe(FailureGeneration),
}

type FinishJob = dyn Fn(&Path, Option<CleanupFailure>) + Send + Sync;

struct Cleanup {
    finished: Event,
    finish_job: Box<FinishJob>,
}

impl Cleanup {
    fn finish(&self, key: &Path, tail: NativeTail) {
        (self.finish_job)(key, clean(key, tail));
        self.finished.set();
    }
}

impl NativeDrain {
    pub fn start(
        finish_job: impl Fn(&Path, Option<CleanupFailure>) + Send + Sync + 'static,
        finish_probe: impl Fn(FailureGeneration, bool) + Send + 'static,
    ) -> io::Result<Arc<Self>> {
        let cleanup = Arc::new(Cleanup {
            finished: Event::new(true)?,
            finish_job: Box::new(finish_job),
        });
        let cancelled = Event::new(false)?;
        let (jobs, rx) = mpsc::sync_channel(1);
        let worker = Arc::clone(&cleanup);
        thread::Builder::new()
            .name("gridthumb-svt-cleanup".into())
            .spawn(move || {
                for task in rx {
                    match task {
                        CleanupTask::Finish(key, tail) => worker.finish(&key, tail),
                        CleanupTask::Probe(generation) => {
                            let fault = generation.get().unwrap();
                            #[cfg(test)]
                            let applied = testing::pause_recovery_probe(&fault.temporary);
                            let removed = fault.temporary_removed();
                            finish_probe(generation, removed);
                            #[cfg(test)]
                            if let Some(applied) = applied {
                                let _ = applied.send(());
                            }
                        }
                    }
                }
            })?;
        Ok(Arc::new(Self {
            jobs,
            cancelled,
            cleanup,
        }))
    }

    pub fn request_probe(&self, generation: &FailureGeneration) -> bool {
        self.jobs
            .try_send(CleanupTask::Probe(Arc::clone(generation)))
            .is_ok()
    }

    /// Called when the sole foreground worker takes a job, under the queue lock.
    pub fn next(self: &Arc<Self>, failure: Arc<OnceLock<CleanupFailure>>) -> NativeRun {
        self.cancelled.reset();
        NativeRun {
            drain: Arc::clone(self),
            failure,
            previous: !self.cleanup.finished.is_set(),
            tail: Mutex::default(),
        }
    }
}

pub(super) struct NativeRun {
    drain: Arc<NativeDrain>,
    failure: Arc<OnceLock<CleanupFailure>>,
    previous: bool,
    tail: Mutex<Option<NativeTail>>,
}

impl NativeRun {
    // Called only for the winning rendering -> cancelled transition, before
    // releasing the queue lock. Late interrupts cannot wake the next job.
    pub fn cancel(&self) {
        self.drain.cancelled.set();
    }

    pub fn has_previous(&self) -> bool {
        self.previous
    }

    pub fn failure(&self) -> Option<CleanupFailure> {
        self.failure.get().cloned()
    }

    pub fn wait_for_previous(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self
                .drain
                .cancelled
                .wait_or(&self.drain.cleanup.finished.0)?,
            "preview cancelled"
        );
        if let Some(failure) = self.failure() {
            return Err(failure.into());
        }
        Ok(())
    }

    pub fn cancelled_before_exit(
        &self,
        thread: &JoinHandle<anyhow::Result<()>>,
    ) -> io::Result<bool> {
        self.drain.cancelled.wait_or(thread)
    }

    pub fn retain(&self, tail: NativeTail) {
        *self.tail.lock().unwrap() = Some(tail);
    }

    /// Transfer ownership only after capture has unwound. If the cleanup
    /// thread is unavailable, finish synchronously before releasing the key.
    pub fn hand_off(&self, key: &Path) -> bool {
        let Some(tail) = self.tail.lock().unwrap().take() else {
            return false;
        };
        self.drain.cleanup.finished.reset();
        if let Err(mpsc::SendError(CleanupTask::Finish(_, tail))) = self
            .drain
            .jobs
            .send(CleanupTask::Finish(key.to_owned(), tail))
        {
            self.drain.cleanup.finish(key, tail);
        }
        true
    }
}

#[cfg(test)]
pub(super) mod testing {
    use std::{
        cell::RefCell,
        collections::HashMap,
        path::{Path, PathBuf},
        sync::{Arc, LazyLock, Mutex, mpsc},
    };

    pub struct Gate {
        pub entered: mpsc::Sender<()>,
        pub release: mpsc::Receiver<()>,
    }

    pub static CACHE_CHECKS: LazyLock<Mutex<HashMap<PathBuf, Gate>>> =
        LazyLock::new(Mutex::default);
    pub struct ProbeGate {
        pub before_check: Gate,
        pub applied: mpsc::Sender<()>,
    }

    pub static RECOVERY_PROBES: LazyLock<Mutex<HashMap<PathBuf, ProbeGate>>> =
        LazyLock::new(Mutex::default);

    pub fn pause_recovery_probe(temporary: &Path) -> Option<mpsc::Sender<()>> {
        let probe = RECOVERY_PROBES.lock().unwrap().remove(temporary)?;
        probe.before_check.wait();
        Some(probe.applied)
    }

    impl Gate {
        pub fn wait(self) {
            let _ = self.entered.send(());
            let _ = self.release.recv();
        }
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum Window {
        Opened(usize),
        Exited(usize),
    }

    pub type Observer = Arc<dyn Fn(Window) + Send + Sync>;

    // Installed on the rendering test thread only. Each real decoder gets
    // its own observer before it starts, including when jobs run concurrently.
    thread_local! {
        pub static ENCODER_EOF: RefCell<Option<Gate>> = const { RefCell::new(None) };
        pub static BEFORE_PUBLISH: RefCell<Option<Gate>> = const { RefCell::new(None) };
        pub static BEFORE_REMOVE: RefCell<Option<Gate>> = const { RefCell::new(None) };
        pub static WINDOW: RefCell<Option<Observer>> = const { RefCell::new(None) };
    }
}
