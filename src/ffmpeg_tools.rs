use std::path::PathBuf;

/// Finder and packaged Windows apps need the bundled tools without a shell PATH.
pub(crate) fn executable(name: &str) -> PathBuf {
    let filename = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    #[cfg(any(windows, target_os = "macos"))]
    if let Ok(exe) = std::env::current_exe()
        && let Some(directory) = exe.parent()
    {
        let bundled = directory.join("fallback").join(&filename);
        if bundled.is_file() {
            return bundled;
        }
    }
    std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path)
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join(&filename))
                .find(|tool| tool.is_file())
        })
        .unwrap_or_else(|| PathBuf::from(name))
}
