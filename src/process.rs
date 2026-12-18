use std::{borrow::Cow, ffi::OsStr, sync::Arc};

pub(crate) fn ffmpeg_command(name: &str, private: bool) -> std::process::Command {
    let mut command = std::process::Command::new(crate::ffmpeg_tools::executable(name));
    if private {
        command
            .env_remove("FFREPORT")
            .stdin(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
    }
    command
}

pub(crate) fn preview_pipe<T>(
    child: &mut std::process::Child,
    cancelled: impl Fn() -> bool + Send,
    transfer: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    use std::{
        thread,
        time::{Duration, Instant},
    };
    thread::scope(|scope| {
        let monitor = scope.spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                if cancelled() || Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    anyhow::bail!("preview stopped");
                }
                match child.try_wait() {
                    Ok(Some(status)) => return Ok(status),
                    Ok(None) => thread::sleep(Duration::from_millis(10)),
                    Err(error) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(error.into());
                    }
                }
            }
        });
        let result = transfer();
        let status = monitor
            .join()
            .map_err(|_| anyhow::anyhow!("FFmpeg monitor stopped"))??;
        anyhow::ensure!(status.success(), "preview process failed");
        result
    })
}

/// Signal the process referenced by the duplicated handle. Its owner still
/// waits for exit before releasing the job's resources.
#[cfg(windows)]
pub(crate) fn terminate_child(child: &std::os::windows::io::OwnedHandle) {
    use std::os::windows::io::{AsRawHandle, RawHandle};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn TerminateProcess(process: RawHandle, exit_code: u32) -> i32;
    }
    // A natural exit racing this call needs no further action.
    unsafe { TerminateProcess(child.as_raw_handle(), 1) };
}

pub(crate) fn probe_file(
    path: &std::path::Path,
) -> Result<ffprobe::FfProbe, ffprobe::FfProbeError> {
    ffprobe::Config::builder()
        .ffprobe_bin(crate::ffmpeg_tools::executable("ffprobe"))
        .run(path)
}

#[allow(dead_code)]
pub trait CommandExt {
    /// Start a child without inheriting pipes being created by another worker.
    fn spawn_piped(&mut self) -> std::io::Result<std::process::Child>;

    /// Adds an argument if `condition` otherwise noop.
    fn arg_if(&mut self, condition: bool, a: impl ArgString) -> &mut Self;

    /// Adds two arguments.
    fn arg2(&mut self, a: impl ArgString, b: impl ArgString) -> &mut Self;

    /// Adds two arguments, the 2nd an option. `None` mean noop.
    fn arg2_opt(&mut self, a: impl ArgString, b: Option<impl ArgString>) -> &mut Self;

    /// Adds two arguments if `condition` otherwise noop.
    fn arg2_if(&mut self, condition: bool, a: impl ArgString, b: impl ArgString) -> &mut Self;
}

impl CommandExt for std::process::Command {
    fn spawn_piped(&mut self) -> std::io::Result<std::process::Child> {
        // On macOS a concurrent spawn can inherit a pipe before close-on-exec
        // is set. A stray writer keeps the reader waiting for EOF even after
        // its decoder exits. Release the lock before any I/O or child waits.
        #[cfg(target_os = "macos")]
        let _guard = {
            static SPAWN: std::sync::Mutex<()> = std::sync::Mutex::new(());
            SPAWN
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        };
        self.spawn()
    }

    fn arg_if(&mut self, c: bool, arg: impl ArgString) -> &mut Self {
        match c {
            true => self.arg(arg.arg_string()),
            false => self,
        }
    }

    fn arg2(&mut self, a: impl ArgString, b: impl ArgString) -> &mut Self {
        self.arg(a.arg_string()).arg(b.arg_string())
    }

    fn arg2_opt(&mut self, a: impl ArgString, b: Option<impl ArgString>) -> &mut Self {
        match b {
            Some(b) => self.arg2(a, b),
            None => self,
        }
    }

    fn arg2_if(&mut self, c: bool, a: impl ArgString, b: impl ArgString) -> &mut Self {
        match c {
            true => self.arg2(a, b),
            false => self,
        }
    }
}

pub trait ArgString {
    fn arg_string(&self) -> Cow<'_, OsStr>;
}

macro_rules! impl_arg_string_as_ref {
    ($t:ty) => {
        impl ArgString for $t {
            fn arg_string(&self) -> Cow<'_, OsStr> {
                Cow::Borrowed(self.as_ref())
            }
        }
    };
}
impl_arg_string_as_ref!(String);
impl_arg_string_as_ref!(&'_ String);
impl_arg_string_as_ref!(&'_ str);
impl_arg_string_as_ref!(&'_ &'_ str);
impl_arg_string_as_ref!(&'_ std::path::Path);
impl_arg_string_as_ref!(&'_ std::path::PathBuf);
impl_arg_string_as_ref!(std::path::PathBuf);

macro_rules! impl_arg_string_display {
    ($t:ty) => {
        impl ArgString for $t {
            fn arg_string(&self) -> Cow<'_, OsStr> {
                Cow::Owned(self.to_string().into())
            }
        }
    };
}
impl_arg_string_display!(u8);
impl_arg_string_display!(&u8);
impl_arg_string_display!(u16);
impl_arg_string_display!(&u16);
impl_arg_string_display!(u32);
impl_arg_string_display!(&u32);
impl_arg_string_display!(i32);
impl_arg_string_display!(&i32);
impl_arg_string_display!(f32);
impl_arg_string_display!(&f32);

impl ArgString for Arc<str> {
    fn arg_string(&self) -> Cow<'_, OsStr> {
        Cow::Borrowed((**self).as_ref())
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn closing_one_pipe_does_not_require_other_children_to_exit() {
    use std::{
        process::{Command, Stdio},
        sync::{Barrier, mpsc},
        thread,
        time::Duration,
    };

    // Match a preview's nine decoders and one encoder. Keep the other
    // children alive while each read waits for its own EOF.
    let start = Barrier::new(10);
    thread::scope(|scope| {
        let tasks: Vec<_> = (0..10)
            .map(|_| {
                scope.spawn(|| {
                    start.wait();
                    Command::new("/bin/cat")
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .spawn_piped()
                        .unwrap()
                })
            })
            .collect();
        let mut children: Vec<_> = tasks.into_iter().map(|t| t.join().unwrap()).collect();
        while let Some(child) = children.pop() {
            let (tx, rx) = mpsc::channel();
            scope.spawn(move || {
                let _ = tx.send(child.wait_with_output());
            });
            let result = rx.recv_timeout(Duration::from_secs(2));
            if result.is_err() {
                for peer in &mut children {
                    let _ = peer.kill();
                    let _ = peer.wait();
                }
            }
            assert!(
                result
                    .expect("peer kept a pipe open")
                    .unwrap()
                    .status
                    .success()
            );
        }
    });
}
