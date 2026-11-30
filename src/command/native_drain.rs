//! A single Windows service worker can overlap its next decoder with the
//! previous SVT drain. The old job stays in the scheduler until cleanup.
use super::vcs::TempOutputCleanup;
use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
    path::{Path, PathBuf},
    ptr,
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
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
    pub encoder: JoinHandle<anyhow::Result<()>>,
    pub temporary: TempOutputCleanup,
}

impl NativeTail {
    fn clean(self) {
        let _ = self.encoder.join();
        self.temporary.remove_before_releasing_key();
    }
}

pub(super) struct NativeDrain {
    cleaned: Arc<Event>,
    cancelled: Event,
    cleanup: mpsc::SyncSender<(PathBuf, NativeTail)>,
}

impl NativeDrain {
    pub fn start(release_key: impl Fn(&Path) + Send + 'static) -> io::Result<Arc<Self>> {
        let cleaned = Arc::new(Event::new(true)?);
        let cancelled = Event::new(false)?;
        let (cleanup, jobs) = mpsc::sync_channel::<(PathBuf, NativeTail)>(1);
        let done = Arc::clone(&cleaned);
        thread::Builder::new()
            .name("gridthumb-svt-cleanup".into())
            .spawn(move || {
                for (key, tail) in jobs {
                    tail.clean();
                    release_key(&key);
                    done.set();
                }
            })?;
        Ok(Arc::new(Self {
            cleaned,
            cancelled,
            cleanup,
        }))
    }

    /// Called when the sole foreground worker takes a job, under the queue lock.
    pub fn next(self: &Arc<Self>) -> NativeRun {
        self.cancelled.reset();
        NativeRun {
            drain: Arc::clone(self),
            previous: !self.cleaned.is_set(),
            tail: Mutex::default(),
            #[cfg(test)]
            encoder_gate: Mutex::default(),
            #[cfg(test)]
            waiting_for_cleanup: Mutex::default(),
        }
    }
}

pub(super) struct NativeRun {
    drain: Arc<NativeDrain>,
    previous: bool,
    tail: Mutex<Option<NativeTail>>,
    #[cfg(test)]
    pub encoder_gate: Mutex<Option<EncoderGate>>,
    #[cfg(test)]
    pub waiting_for_cleanup: Mutex<Option<mpsc::Sender<()>>>,
}

#[cfg(test)]
#[derive(Debug)]
pub(super) struct EncoderGate {
    pub entered: mpsc::Sender<()>,
    pub release: mpsc::Receiver<()>,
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

    pub fn wait_for_previous(&self) -> anyhow::Result<()> {
        #[cfg(test)]
        if let Some(waiting) = self.waiting_for_cleanup.lock().unwrap().take() {
            let _ = waiting.send(());
        }
        anyhow::ensure!(
            !self.drain.cancelled.wait_or(&self.drain.cleaned.0)?,
            "preview cancelled"
        );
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
        self.drain.cleaned.reset();
        if let Err(error) = self.drain.cleanup.send((key.to_owned(), tail)) {
            error.0.1.clean();
            self.drain.cleaned.set();
            return false;
        }
        true
    }
}
