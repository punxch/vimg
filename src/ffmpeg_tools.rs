use std::path::PathBuf;

/// The portable Windows package keeps the full FFmpeg tools and their DLLs
/// together, separate from the native preview's small avfilter.
pub(crate) fn executable(name: &str) -> PathBuf {
    #[cfg(windows)]
    if let Ok(exe) = std::env::current_exe()
        && let Some(directory) = exe.parent()
    {
        let bundled = directory.join("fallback").join(format!("{name}.exe"));
        if bundled.is_file() {
            return bundled;
        }
    }
    PathBuf::from(name)
}
