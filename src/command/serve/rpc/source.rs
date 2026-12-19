use super::PreviewRun;
use crate::command::{MediaDescriptor, extract::LOCAL_INPUT, frame_schedule::Rational};
use crate::process::CommandExt;
use anyhow::{Context, ensure};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    process::Stdio,
    time::SystemTime,
};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct Source {
    pub(super) path: PathBuf,
    identity: (u64, u64),
    modified: SystemTime,
    bytes: u64,
}

impl Source {
    pub(super) fn read(path: &Path) -> anyhow::Result<Self> {
        let ext = path
            .extension()
            .and_then(|ext| ext.to_str())
            .context("Missing extension")?;
        ensure!(
            ["mp4", "mov", "mkv", "avi", "webm"]
                .iter()
                .any(|allowed| ext.eq_ignore_ascii_case(allowed))
        );
        ensure!(
            path.is_absolute()
                && !path
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
        );
        #[cfg(windows)]
        {
            use std::path::{Component, Prefix};
            use windows_sys::Win32::{
                Storage::FileSystem::GetDriveTypeW, System::WindowsProgramming::*,
            };
            let Some(Component::Prefix(prefix)) = path.components().next() else {
                anyhow::bail!("Missing drive");
            };
            let Prefix::Disk(drive) = prefix.kind() else {
                anyhow::bail!("Unsupported drive");
            };
            ensure!(!path.as_os_str().as_encoded_bytes()[2..].contains(&b':'));
            let root = [u16::from(drive), b':' as u16, b'\\' as u16, 0];
            // The buffer is a nul-terminated drive root for the duration of the call.
            ensure!(matches!(
                unsafe { GetDriveTypeW(root.as_ptr()) },
                DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_CDROM | DRIVE_RAMDISK
            ));
            for dir in path
                .ancestors()
                .skip(1)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
            {
                require_plain(&fs::symlink_metadata(dir)?)?;
            }
        }
        let meta = fs::symlink_metadata(path)?;
        require_plain(&meta)?;
        ensure!(meta.is_file());
        #[cfg(target_os = "macos")]
        {
            use std::{ffi::CString, mem::MaybeUninit, os::macos::fs::MetadataExt};
            const SF_DATALESS: u32 = 0x4000_0000;
            ensure!(meta.st_flags() & SF_DATALESS == 0);
            let name = CString::new(path.as_os_str().as_encoded_bytes())?;
            let mut info = MaybeUninit::<libc::statfs>::uninit();
            // statfs initializes info on success, before we read the flags.
            ensure!(unsafe { libc::statfs(name.as_ptr(), info.as_mut_ptr()) } == 0);
            ensure!(unsafe { info.assume_init() }.f_flags & libc::MNT_LOCAL as u32 != 0);
        }
        let file = File::open(path)?;
        let meta = file.metadata()?;
        require_plain(&meta)?;
        ensure!(meta.is_file());
        let path = path.canonicalize()?;
        #[cfg(windows)]
        let path = PathBuf::from(
            path.to_str()
                .and_then(|p| p.strip_prefix(r"\\?\"))
                .context("Invalid local path")?,
        );
        #[cfg(windows)]
        let identity = {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::*;
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            // file owns the handle while Windows fills the metadata buffer.
            ensure!(unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0);
            (
                u64::from(info.dwVolumeSerialNumber),
                (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            )
        };
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino())
        };
        Ok(Self {
            path,
            identity,
            modified: meta.modified()?,
            bytes: meta.len(),
        })
    }

    pub(super) fn current(&self) -> bool {
        Self::read(&self.path).is_ok_and(|now| now == *self)
    }

    pub(super) fn probe(&self, run: &PreviewRun) -> anyhow::Result<MediaDescriptor> {
        let media = probe_json(
            &self.path,
            run,
            &[
                "-select_streams",
                "V:0",
                "-show_entries",
                "format=duration,start_time:stream=width,height,time_base,codec_name,start_time:stream_side_data=rotation",
            ],
        )?;
        let video = &media["streams"][0];
        let dimension = |name: &str| {
            video[name]
                .as_u64()
                .filter(|v| (1..=65535).contains(v))
                .context("Invalid dimension")
        };
        let (mut width, mut height) = (dimension("width")?, dimension("height")?);
        if video["side_data_list"].as_array().is_some_and(|items| {
            items.iter().any(|s| {
                s["rotation"]
                    .as_i64()
                    .is_some_and(|r| r.rem_euclid(180) == 90)
            })
        }) {
            std::mem::swap(&mut width, &mut height);
        }
        ensure!(width * 160 >= height && width * 160 * 3 <= height * 8190);
        let duration_s: f32 = media["format"]["duration"]
            .as_str()
            .context("No duration")?
            .parse()?;
        ensure!(duration_s.is_finite() && duration_s > 0.);
        let (num, den) = video["time_base"]
            .as_str()
            .and_then(|tb| tb.split_once('/'))
            .context("No time base")?;
        Ok(MediaDescriptor {
            timing: crate::command::MediaTiming::from_probe(
                media["format"]["start_time"].as_str(),
                video["start_time"].as_str(),
            ),
            duration_s: Some(duration_s),
            width: Some(width as u32),
            height: Some(height as u32),
            codec: Some(video["codec_name"].as_str().context("No codec")?.to_owned()),
            source_time_base: Some(Rational::new(num.parse()?, den.parse()?)),
        })
    }
}

pub(super) fn probe_json(path: &Path, run: &PreviewRun, options: &[&str]) -> anyhow::Result<Value> {
    ensure!(!run.is_cancelled());
    let mut child = crate::process::ffmpeg_command("ffprobe", true)
        .args(LOCAL_INPUT)
        .args(["-v", "error", "-of", "json"])
        .args(options)
        .arg(path)
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn_piped()?;
    let stdout = child.stdout.take().unwrap();
    let data = crate::process::preview_pipe(
        &mut child,
        || run.is_cancelled(),
        move || {
            let mut data = Vec::new();
            stdout.take(65537).read_to_end(&mut data)?;
            ensure!(data.len() <= 65536);
            Ok(data)
        },
    )?;
    Ok(serde_json::from_slice(&data)?)
}

pub(super) fn require_plain(metadata: &fs::Metadata) -> anyhow::Result<()> {
    ensure!(!metadata.file_type().is_symlink());
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::*;
        let excluded = FILE_ATTRIBUTE_OFFLINE
            | FILE_ATTRIBUTE_REPARSE_POINT
            | FILE_ATTRIBUTE_RECALL_ON_OPEN
            | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
        ensure!(metadata.file_attributes() & excluded == 0);
    }
    Ok(())
}
