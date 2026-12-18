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
