//! Decode and scale one short video once, keeping FFmpeg's per-window CFR clocks.

use super::{
    AuthorityRecords, CaptureFrame, CapturePlan, CommandExt, Extract, FFMPEG_THREADS_PER_CAPTURE,
    FrameBarrier, LOCAL_INPUT, PipeExtractStream, SourceSelection,
};
use anyhow::{Context, ensure};
use image::RgbImage;
use std::{
    fmt::Write,
    io::{BufRead, BufReader, Read},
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
        media.timing.known()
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

#[derive(Clone, Copy)]
struct SharedOutput {
    dimensions: (u32, u32),
    windows: usize,
    frames: usize,
    allow_padding: bool,
}

impl Extract {
    pub(crate) fn stream_shared(
        plan: &CapturePlan,
        authority: bool,
    ) -> anyhow::Result<PipeExtractStream> {
        let windows = plan.windows().len();
        let output = SharedOutput {
            dimensions: plan.frame_dimensions(),
            windows,
            frames: plan.capture_frames(),
            allow_padding: plan.media().timing.shifted(),
        };
        let mut cmd = shared_command(plan, authority)?;
        let (sender, receiver) = sync_channel(windows * 2);
        let frame_barrier = Arc::new(FrameBarrier::new(1));
        let authority_records = authority.then(|| Arc::new(Mutex::new(vec![None; windows])));
        let cancel = frame_barrier.clone();
        let records = authority_records.clone();
        let worker = thread::spawn(move || {
            let result = run_shared(&mut cmd, output, &sender, &cancel, records);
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

fn shared_command(plan: &CapturePlan, authority: bool) -> anyhow::Result<Command> {
    let (w, h) = plan.frame_dimensions();
    let windows = plan.windows();
    let timing = plan.media().timing;
    let origin = timing.container_us.context("missing container origin")?;
    let shifted = timing.shifted();
    let mut graph = format!(
        "[0:V:0]scale={w}:{h}:flags=bicubic,format=rgb24,split={}",
        windows.len()
    );
    for i in 0..windows.len() {
        write!(graph, "[v{i}]").unwrap();
    }
    for (i, window) in windows.iter().enumerate() {
        let offset = plan.schedules()[i].source_pts_offset();
        let trim = if shifted {
            // The seek is relative, but -copyts keeps the filter input on the
            // absolute source timeline. Rescale each boundary exactly once.
            let end = window.source_end_pts(plan.media().source_time_base, origin)?;
            format!("start_pts={offset}:end_pts={end}")
        } else {
            let start = window.start_s();
            let end = f64::from(start) + f64::from(window.duration_s());
            format!("start={start}:end={end:.6}")
        };
        // Rawvideo has no stream IDs. Tag one extra row *after* scaling, so
        // mux order can be checked without trusting the order of stderr stats.
        write!(
            graph,
            ";[v{i}]trim={trim},setpts=PTS-({offset}),pad=iw:ih+1:0:0:color=0x47ab{i:02x}[t{i}]"
        )
        .unwrap();
    }
    let mut cmd = crate::process::ffmpeg_command("ffmpeg", plan.local_only);
    if plan.local_only {
        cmd.args(LOCAL_INPUT);
    }
    cmd.args(["-nostdin", "-v", "error", "-xerror"])
        .arg_if(authority || shifted, "-copyts")
        .arg2("-threads", FFMPEG_THREADS_PER_CAPTURE)
        .arg2_if(shifted, "-ss", windows[0].start_s())
        .arg2("-i", plan.video())
        .arg2("-filter_complex", graph);
    for i in 0..windows.len() {
        cmd.arg2("-map", format!("[t{i}]"));
    }
    cmd.arg2("-r", windows[0].ffmpeg_frame_rate_arg())
        .args(["-fps_mode", "cfr", "-threads:v", "1", "-pix_fmt", "rgb24"])
        // -frames:v synchronizes mapped streams to the shortest one. When
        // the container origin shifts a window beyond EOF, keep the full
        // output of its peers and extend only that window in the receiver.
        .arg2_if(shifted, "-t", windows[0].duration_s())
        .arg2_if(!shifted, "-frames:v", windows[0].frame_count() as u32)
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
    Ok(cmd)
}

fn run_shared(
    cmd: &mut Command,
    output: SharedOutput,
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
        let (last, counts) = crate::process::preview_pipe(
            &mut child,
            || cancel.is_cancelled(),
            move || read_tiles(BufReader::new(stdout), output, sender),
        )?;
        if let (Some(stats), Some(records)) = (stats, records) {
            let text = stats
                .join()
                .map_err(|_| anyhow::anyhow!("FFmpeg stats reader stopped"))??;
            let selected = selections(&text, &counts, output.frames)?;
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
    mut pipe: impl BufRead,
    output: SharedOutput,
    sender: &SyncSender<anyhow::Result<CaptureFrame>>,
) -> anyhow::Result<(CaptureFrame, Vec<usize>)> {
    let SharedOutput {
        dimensions: (width, height),
        windows,
        frames,
        allow_padding,
    } = output;
    let row = width as usize * 3;
    let mut tag = vec![0; row];
    let mut counts = vec![0; windows];
    let mut last = vec![None; windows];
    let mut pending = None;
    for animation_index in 0..frames {
        for capture_index in 0..windows {
            if pending.is_none() && !pipe.fill_buf()?.is_empty() {
                let mut rgb = vec![0; row * height as usize];
                pipe.read_exact(&mut rgb)
                    .context("incomplete shared tile")?;
                pipe.read_exact(&mut tag)
                    .context("missing shared tile tag")?;
                let index = tag[2] as usize;
                ensure!(
                    index < windows
                        && tag
                            .chunks_exact(3)
                            .all(|pixel| pixel == [0x47, 0xab, index as u8]),
                    "invalid shared tile tag"
                );
                pending = Some((index, rgb));
            }
            if pending.as_ref().is_some_and(|(i, _)| *i == capture_index) {
                ensure!(
                    counts[capture_index] == animation_index,
                    "ended window resumed"
                );
                let (_, rgb) = pending.take().unwrap();
                last[capture_index] = Some(Arc::new(
                    RgbImage::from_raw(width, height, rgb).context("invalid shared tile")?,
                ));
                counts[capture_index] += 1;
            } else {
                // Streams start together. A missing slot can only be the
                // tail of a later window. It must never reappear.
                ensure!(
                    allow_padding
                        && capture_index > 0
                        && animation_index > 0
                        && pending
                            .as_ref()
                            .is_none_or(|(i, _)| *i == 0 || *i > capture_index),
                    "unexpected shared tile order at frame {animation_index}, window {capture_index}"
                );
            }
            let tile = CaptureFrame {
                capture_index,
                animation_index,
                image: Arc::clone(
                    last[capture_index]
                        .as_ref()
                        .context("empty shared window")?,
                ),
            };
            if animation_index + 1 == frames && capture_index + 1 == windows {
                ensure!(
                    pending.is_none() && pipe.fill_buf()?.is_empty(),
                    "extra shared tiles"
                );
                return Ok((tile, counts));
            }
            sender.send(Ok(tile)).context("capture receiver closed")?;
        }
    }
    anyhow::bail!("empty shared capture")
}

fn selections(
    text: &str,
    counts: &[usize],
    frames: usize,
) -> anyhow::Result<Vec<Vec<SourceSelection>>> {
    let mut streams = vec![String::new(); counts.len()];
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
        .zip(counts)
        .map(|(s, &actual)| super::window_selections(s, actual, frames))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(windows: usize, frames: usize, allow_padding: bool) -> SharedOutput {
        SharedOutput {
            dimensions: (1, 1),
            windows,
            frames,
            allow_padding,
        }
    }

    #[test]
    fn demux_checks_every_window_and_strips_tags() {
        let bytes = [1, 2, 3, 0x47, 0xab, 0, 4, 5, 6, 0x47, 0xab, 1];
        let (tx, rx) = sync_channel(4);
        let (last, _) = read_tiles(&bytes[..], layout(2, 1, false), &tx).unwrap();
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
            assert!(read_tiles(invalid, layout(2, 1, false), &tx).is_err());
        }
    }

    #[test]
    fn each_shifted_window_repeats_its_own_last_tile_and_timestamp() {
        // Three windows end after three, two and one real frame respectively.
        let mut raw = Vec::new();
        for (slot, value) in [(0, 1), (1, 2), (2, 3), (0, 4), (1, 5), (0, 6)] {
            raw.extend([value, 0, 0, 0x47, 0xab, slot]);
        }
        let (tx, rx) = sync_channel(9);
        let (last, counts) = read_tiles(&raw[..], layout(3, 3, true), &tx).unwrap();
        assert_eq!(counts, [3, 2, 1]);
        let actual: Vec<_> = rx
            .try_iter()
            .map(Result::unwrap)
            .chain([last])
            .map(|tile| tile.image.as_raw()[0])
            .collect();
        assert_eq!(actual, [1, 2, 3, 4, 5, 3, 6, 5, 3]);
        let stats = "0 0 2 100 1/1000\n1 0 5 700 1/1000\n2 0 9 950 1/1000\n0 1 3 150 1/1000\n1 1 6 750 1/1000\n0 2 4 200 1/1000\n";
        let selected = selections(stats, &counts, 3).unwrap();
        assert_eq!(
            selected.iter().map(|v| v[2].source_pts).collect::<Vec<_>>(),
            [200, 750, 950]
        );
        assert!(selections(stats, &[3, 3, 1], 3).is_err());
        assert!(selections(stats, &[3, 1, 1], 3).is_err());
    }

    #[test]
    fn shifted_padding_rejects_missing_first_tiles_and_resumed_or_partial_windows() {
        for tags in [
            vec![0, 0, 1],
            vec![0, 1, 0, 0, 1],
            vec![0, 1, 0, 1],
            vec![0, 1, 0, 1, 0, 2],
        ] {
            let raw: Vec<_> = tags
                .into_iter()
                .flat_map(|i| [0, 0, 0, 0x47, 0xab, i])
                .collect();
            let (tx, _rx) = sync_channel(6);
            assert!(read_tiles(&raw[..], layout(2, 3, true), &tx).is_err());
        }
        let mut partial = [0, 1, 0, 1, 0]
            .into_iter()
            .flat_map(|i| [0, 0, 0, 0x47, 0xab, i])
            .collect::<Vec<_>>();
        partial.push(0);
        let (tx, _rx) = sync_channel(6);
        assert!(read_tiles(&partial[..], layout(2, 3, true), &tx).is_err());
    }

    #[test]
    fn mux_stats_are_ordered_per_window_not_globally() {
        let stats = "1 0 7 350 1/1000\n0 0 1 50 1/1000\n0 1 2 100 1/1000\n1 1 8 400 1/1000\n";
        let selected = selections(stats, &[2, 2], 2).unwrap();
        assert_eq!(selected[0][1].source_pts, 100);
        assert_eq!(selected[1][0].source_pts, 350);
        assert!(selections(stats, &[3, 3], 3).is_err());
        assert!(selections(stats, &[2], 2).is_err());
        assert!(selections(&stats.replace("1 1 8", "1 0 8"), &[2, 2], 2).is_err());
    }
}
