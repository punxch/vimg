//! Decode and scale one short video once, keeping FFmpeg's per-window CFR clocks.

use super::{
    AuthorityRecords, CaptureFrame, CapturePlan, CommandExt, Extract, FFMPEG_THREADS_PER_CAPTURE,
    FrameBarrier, LOCAL_INPUT, PipeExtractStream, SourceSelection, parse_source_frames,
};
use anyhow::{Context, ensure};
use image::RgbImage;
use std::{
    fmt::Write,
    io::{BufReader, Read},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        mpsc::{SyncSender, sync_channel},
    },
    thread,
};

impl CapturePlan {
    /// Only called for the fixed 3x3 animated preview. For longer videos,
    /// seeks avoid decoding the gaps and keep distant GOPs independent.
    pub(crate) fn can_share_decode(&self) -> bool {
        let media = self.media();
        let (width, height) = self.frame_dimensions();
        let Some(first) = self.windows().first() else {
            return false;
        };
        let window = first.duration_s();
        let scaled_width =
            (f64::from(media.width) * f64::from(height) / f64::from(media.height)).round() as u32;
        let supported_container = self
            .video()
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|ext| {
                ["mkv", "mp4", "mov"]
                    .iter()
                    .any(|e| ext.eq_ignore_ascii_case(e))
            });
        media.zero_start
            && matches!(media.codec.as_str(), "h264" | "hevc")
            && supported_container
            && media.duration_s > window
            && media.duration_s / self.capture_count() as f32 <= window * 0.5
            && self.windows().last().is_some_and(|w| w.start_s() > first.start_s())
            // At most nine 512x160 RGB tiles per grid, two grids in the queue.
            && (1..=512).contains(&width)
            // CLI scale=-1 may give an odd width. RPC always requests the exact dimensions.
            && (self.local_only || scaled_width == width)
    }
}

impl Extract {
    pub(crate) fn stream_shared(
        plan: &CapturePlan,
        authority: bool,
    ) -> anyhow::Result<PipeExtractStream> {
        let windows = plan.windows().len();
        let frames = plan.capture_frames();
        let dimensions = plan.frame_dimensions();
        let mut cmd = shared_command(plan, authority);
        let (sender, receiver) = sync_channel(windows * 2);
        let frame_barrier = Arc::new(FrameBarrier::new(1));
        let authority_records = authority.then(|| Arc::new(Mutex::new(vec![None; windows])));
        let cancel = frame_barrier.clone();
        let records = authority_records.clone();
        let worker = thread::spawn(move || {
            let result = run_shared(
                &mut cmd, dimensions, windows, frames, &sender, &cancel, records,
            );
            if let Err(error) = result {
                let _ = sender.send(Err(error));
            }
        });
        Ok(PipeExtractStream {
            receiver: Some(receiver),
            workers: vec![worker],
            authority_records,
            frame_barrier,
        })
    }
}

fn shared_command(plan: &CapturePlan, authority: bool) -> Command {
    let (w, h) = plan.frame_dimensions();
    let windows = plan.windows();
    let mut graph = format!(
        "[0:V:0]scale={w}:{h}:flags=bicubic,format=rgb24,split={}",
        windows.len()
    );
    for i in 0..windows.len() {
        write!(graph, "[v{i}]").unwrap();
    }
    for (i, window) in windows.iter().enumerate() {
        let start = window.start_s();
        let end = f64::from(start) + f64::from(window.duration_s());
        let offset = plan.schedules()[i].source_pts_offset();
        // Rawvideo has no stream IDs. Tag one extra row *after* scaling, so
        // mux order can be checked without trusting the order of stderr stats.
        write!(graph, ";[v{i}]trim=start={start}:end={end:.6},setpts=PTS-({offset}),pad=iw:ih+1:0:0:color=0x47ab{i:02x}[t{i}]").unwrap();
    }
    let mut cmd = crate::process::ffmpeg_command("ffmpeg", plan.local_only);
    if plan.local_only {
        cmd.args(LOCAL_INPUT);
    }
    cmd.args(["-nostdin", "-v", "error", "-xerror"])
        .arg_if(authority, "-copyts")
        .arg2("-threads", FFMPEG_THREADS_PER_CAPTURE)
        .arg2("-i", plan.video())
        .arg2("-filter_complex", graph);
    for i in 0..windows.len() {
        cmd.arg2("-map", format!("[t{i}]"));
    }
    cmd.arg2("-r", windows[0].ffmpeg_frame_rate_arg())
        .args(["-fps_mode", "cfr", "-threads:v", "1", "-pix_fmt", "rgb24"])
        .arg2("-frames:v", windows[0].frame_count() as u32)
        .args(["-max_interleave_delta", "0", "-f", "rawvideo"]);
    if authority {
        cmd.args([
            "-stats_mux_pre",
            "pipe:2",
            "-stats_mux_pre_fmt",
            "{sidx} {n} {ni} {ptsi} {tbi}",
        ]);
    }
    cmd.arg("pipe:1")
        .stdout(Stdio::piped())
        .stderr(if authority {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    cmd
}

fn run_shared(
    cmd: &mut Command,
    dimensions: (u32, u32),
    windows: usize,
    frames: usize,
    sender: &SyncSender<anyhow::Result<CaptureFrame>>,
    cancel: &FrameBarrier,
    records: Option<AuthorityRecords>,
) -> anyhow::Result<()> {
    ensure!(!cancel.is_cancelled(), "FFmpeg capture stopped");
    let mut child = cmd
        .spawn_piped()
        .context("starting shared FFmpeg capture")?;
    #[cfg(windows)]
    if let Err(error) = cancel.track(&child) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    let stdout = child.stdout.take().expect("piped FFmpeg stdout");
    let stderr = child.stderr.take();
    let last = thread::scope(|scope| -> anyhow::Result<_> {
        let stats = stderr.map(|pipe| {
            scope.spawn(move || {
                let mut text = String::new();
                pipe.take(65537).read_to_string(&mut text)?;
                ensure!(text.len() <= 65536, "oversized FFmpeg capture stats");
                Ok::<_, anyhow::Error>(text)
            })
        });
        let last = crate::process::preview_pipe(
            &mut child,
            || cancel.is_cancelled(),
            move || read_tiles(BufReader::new(stdout), dimensions, windows, frames, sender),
        )?;
        if let (Some(stats), Some(records)) = (stats, records) {
            let text = stats
                .join()
                .map_err(|_| anyhow::anyhow!("FFmpeg stats reader stopped"))??;
            let selected = selections(&text, windows, frames)?;
            *records.lock().unwrap() = selected.into_iter().map(Some).collect();
        }
        Ok(last)
    })?;
    // The consumer stops receiving at the last tile. Don't let it publish
    // until FFmpeg has exited successfully and any authority records are valid.
    sender.send(Ok(last)).context("capture receiver closed")?;
    Ok(())
}

fn read_tiles(
    mut pipe: impl Read,
    (width, height): (u32, u32),
    windows: usize,
    frames: usize,
    sender: &SyncSender<anyhow::Result<CaptureFrame>>,
) -> anyhow::Result<CaptureFrame> {
    let row = width as usize * 3;
    let mut tag = vec![0; row];
    for animation_index in 0..frames {
        for capture_index in 0..windows {
            let mut rgb = vec![0; row * height as usize];
            pipe.read_exact(&mut rgb)
                .context("incomplete shared tile")?;
            pipe.read_exact(&mut tag)
                .context("missing shared tile tag")?;
            ensure!(
                tag.chunks_exact(3)
                    .all(|pixel| pixel == [0x47, 0xab, capture_index as u8]),
                "unexpected shared tile order at frame {animation_index}, window {capture_index}"
            );
            let tile = CaptureFrame {
                capture_index,
                animation_index,
                image: Arc::new(
                    RgbImage::from_raw(width, height, rgb).context("invalid shared tile")?,
                ),
            };
            if animation_index + 1 == frames && capture_index + 1 == windows {
                ensure!(pipe.read(&mut [0])? == 0, "extra shared tiles");
                return Ok(tile);
            }
            sender.send(Ok(tile)).context("capture receiver closed")?;
        }
    }
    anyhow::bail!("empty shared capture")
}

fn selections(
    text: &str,
    windows: usize,
    frames: usize,
) -> anyhow::Result<Vec<Vec<SourceSelection>>> {
    let mut streams = vec![String::new(); windows];
    for line in text.lines() {
        let (index, stats) = line
            .split_once(' ')
            .context("invalid shared capture stats")?;
        let stream = streams
            .get_mut(index.parse::<usize>()?)
            .context("invalid shared window")?;
        writeln!(stream, "{stats}")?;
    }
    streams
        .iter()
        .map(|s| parse_source_frames(s, frames))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demux_checks_every_window_and_strips_tags() {
        let bytes = [1, 2, 3, 0x47, 0xab, 0, 4, 5, 6, 0x47, 0xab, 1];
        let (tx, rx) = sync_channel(4);
        let last = read_tiles(&bytes[..], (1, 1), 2, 1, &tx).unwrap();
        let first = rx.recv().unwrap().unwrap();
        assert_eq!(first.image.as_raw(), &[1, 2, 3]);
        assert_eq!(last.image.as_raw(), &[4, 5, 6]);
        assert_eq!((first.capture_index, last.capture_index), (0, 1));
        assert!(rx.try_recv().is_err());
        let mut duplicate = bytes;
        duplicate[11] = 0;
        let mut extra = bytes.to_vec();
        extra.push(0);
        for invalid in [&bytes[..11], &duplicate[..], &extra[..]] {
            let (tx, _rx) = sync_channel(2);
            assert!(read_tiles(invalid, (1, 1), 2, 1, &tx).is_err());
        }
    }

    #[test]
    fn mux_stats_are_ordered_per_window_not_globally() {
        let stats = "1 0 7 350 1/1000\n0 0 1 50 1/1000\n0 1 2 100 1/1000\n1 1 8 400 1/1000\n";
        let selected = selections(stats, 2, 2).unwrap();
        assert_eq!(selected[0][1].source_pts, 100);
        assert_eq!(selected[1][0].source_pts, 350);
        assert!(selections(stats, 2, 3).is_err());
        assert!(selections(stats, 1, 2).is_err());
        assert!(selections(&stats.replace("1 1 8", "1 0 8"), 2, 2).is_err());
    }
}
