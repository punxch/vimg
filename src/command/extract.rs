use crate::{
    command::{
        CaptureFrame, CapturePlan, DurationOrPercent, HumanDuration, SourceSelection,
        frame_schedule::{CaptureWindow, Rational},
        parse_source_frames, sh_escape,
    },
    process::CommandExt,
};
use anyhow::{Context, ensure};
use image::RgbImage;
use rayon::prelude::*;
use std::{
    fmt, fs,
    io::{BufReader, ErrorKind, Read},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
};

mod shared;

/// Generate capture bmp images from a video using ffmpeg.
#[derive(clap::Parser, Debug, Clone)]
#[group(skip)]
pub struct Extract {
    #[arg(skip)]
    pub(super) local_only: bool,

    /// Number of equidistant points in the video to capture.
    #[arg(long, short)]
    pub number: u32,

    /// Time or percentage at the start to ignore when calculating capture points.
    #[arg(long = "ignore-start", default_value = "0s")]
    pub ignore_start: DurationOrPercent,

    /// Time or percentage at the end to ignore when calculating capture points.
    #[arg(long = "ignore-end", default_value = "0s")]
    pub ignore_end: DurationOrPercent,

    /// Number of frames to output for each capture (greater than 1 for animated captures).
    ///
    /// Defaults to 1 (extract), 30 (vcs).
    #[arg(long, short = 'f')]
    pub capture_frames: Option<u32>,

    /// Duration per capture for multi-frame captures.
    #[arg(long, short = 't', default_value = "1500ms")]
    pub capture_time: HumanDuration,

    /// Ffmpeg vfilter.
    #[arg(long)]
    pub vfilter: Option<String>,

    /// Number of threads / concurrent ffmpeg calls. 0=auto.
    #[arg(long, short = 'T', default_value_t = 4)]
    pub threads: usize,

    /// Directory to write capture images into. Defaults to the current directory.
    #[arg(long)]
    pub output_dir: Option<PathBuf>,

    /// Video file input.
    #[arg(required = true)]
    pub video: PathBuf,

    /// Media properties supplied by a caller that has already probed the video.
    #[arg(skip)]
    pub media: Option<MediaDescriptor>,
}

/// Optional media properties used to avoid repeating ffprobe work in preview services.
#[derive(Clone, Debug, Default)]
pub struct MediaDescriptor {
    pub(crate) timing: super::MediaTiming,
    pub duration_s: Option<f32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Codec name of the selected video stream, used for backend eligibility.
    pub codec: Option<String>,
    /// Time base of the selected video stream, used to materialize frame schedules.
    pub source_time_base: Option<Rational>,
}

impl Extract {
    pub fn run(&self) -> anyhow::Result<ExtractData> {
        let Self {
            number,
            ignore_start,
            ignore_end,
            threads,
            video,
            output_dir,
            ..
        } = self;

        let video_duration_s = crate::process::probe_file(video)?
            .format
            .duration
            .context("invalid video duration")?
            .parse::<f32>()
            .context("invalid video duration")?;

        let duration_s = video_duration_s
            - ignore_start.to_secs(video_duration_s)
            - ignore_end.to_secs(video_duration_s);

        ensure!(
            duration_s > 0.0,
            "invalid negative video duration minus offsets"
        );

        let out_dir = match output_dir {
            Some(dir) => {
                fs::create_dir_all(dir)?;
                dir.clone()
            }
            None => PathBuf::from("."),
        };

        rayon::ThreadPoolBuilder::new()
            .num_threads(*threads)
            .build()?
            .install(|| {
                let out_templates = (0..*number)
                    .into_par_iter()
                    .map(|n| {
                        let interval = duration_s / *number as f32;
                        let start_s = ignore_start.to_secs(video_duration_s)
                            + interval * 0.5
                            + interval * n as f32;
                        let start_s = start_s.min(video_duration_s - self.capture_time.seconds);
                        let out_template = self.out_template(start_s, duration_s);
                        self.capture(start_s, &out_template)?;
                        Ok(out_template)
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?;

                let warnings = self.fix_missing(&out_templates, &out_dir)?;

                Ok(ExtractData { warnings })
            })
    }

    pub fn capture_frames(&self) -> u32 {
        self.capture_frames.unwrap_or(1)
    }

    fn out_template(&self, start_s: f32, duration_s: f32) -> OutTemplate {
        let prefix = self.video.with_extension("");
        let prefix = prefix.file_name().unwrap_or_default().to_string_lossy();

        OutTemplate::new(prefix, start_s as _, duration_s as _, self.capture_frames())
    }

    fn capture(&self, start_s: f32, out_template: &OutTemplate) -> anyhow::Result<()> {
        let Self {
            capture_time,
            vfilter,
            output_dir,
            video,
            ..
        } = self;
        let capture_frames = self.capture_frames();
        ensure!(
            capture_frames > 0,
            "invalid capture-frames must be non-zero"
        );
        ensure!(
            capture_time.seconds > 0.0,
            "invalid capture-time must be non-zero"
        );

        let mut out = match output_dir {
            Some(dir) => dir.clone(),
            None => PathBuf::from("."),
        };
        out.push(out_template.to_string());

        let out = Command::new(crate::ffmpeg_tools::executable("ffmpeg"))
            .arg2("-ss", start_s)
            .arg2("-t", capture_time.seconds)
            .arg2("-i", video)
            .arg2("-r", format!("{capture_frames}/{}", capture_time.seconds))
            .arg2("-fps_mode", "cfr")
            .arg2_opt("-vf", vfilter.as_ref())
            .arg2("-vframes", capture_frames)
            .arg("-y")
            .arg(&out)
            .output()?;

        ensure!(
            out.status.success(),
            "ffmpeg capture failed\n---stderr---\n{}\n------",
            String::from_utf8_lossy(&out.stderr).trim(),
        );

        Ok(())
    }

    /// Check extractions and fix missing. Returns a list of warnings.
    ///
    /// In fairly rare cases ffmpeg can fail to extract the expected number of frames.
    /// Auto fixing will simply cover these missing frames with duplicates of the previous frame.
    fn fix_missing(
        &self,
        extracts: &[OutTemplate],
        temp_dir: &Path,
    ) -> anyhow::Result<Vec<String>> {
        let mut warnings = Vec::new();

        // ensure all captures exist
        for tmpl in extracts {
            let mut first = temp_dir.to_path_buf();
            first.push(tmpl.with_frame(1));
            ensure!(first.is_file(), "Failed to extract: {}", sh_escape(&first));

            let mut prev = first;
            let mut fixes = 0;
            for f in 2..=self.capture_frames() {
                let mut next = temp_dir.to_path_buf();
                next.push(tmpl.with_frame(f));
                if !next.is_file() {
                    fs::hard_link(&prev, &next).or_else(|_| fs::copy(&prev, &next).map(|_| ()))?;
                    fixes += 1;
                }
                prev = next;
            }
            if fixes != 0 {
                warnings.push(format!(
                    "Duplicated {fixes} captures to cover missing {tmpl} frames"
                ));
            }
        }

        Ok(warnings)
    }

    pub(crate) fn stream_pipe(
        plan: &CapturePlan,
        authority: bool,
    ) -> anyhow::Result<PipeExtractStream> {
        // Every grid frame needs one image from each sampling point. Start one
        // single-threaded process per point and synchronize after each frame so a
        // fast producer cannot fill the bounded channel with future frames.
        let process_count = plan.windows().len().max(1);
        let (sender, receiver) = sync_channel((process_count * 2).max(1));
        let frame_barrier = Arc::new(FrameBarrier::new(process_count));
        let authority_records = authority.then(|| Arc::new(Mutex::new(vec![None; process_count])));
        let semaphore = Arc::new(Semaphore::new(plan.concurrency().max(1)));
        let mut workers = Vec::with_capacity(process_count);
        let (frame_w, frame_h) = plan.frame_dimensions();
        let video = plan.video().to_path_buf();
        let local_only = plan.local_only;
        let vfilter = if local_only {
            // FFmpeg scale=-1 can round to an odd width. The pipe expects the
            // exact (even) dimensions materialized by the capture plan.
            Some(format!("scale={frame_w}:{frame_h}:flags=bicubic"))
        } else {
            plan.vfilter().map(str::to_owned)
        };
        for window in plan.windows().iter().copied() {
            let source_offset = plan.schedules()[window.capture_index()].source_pts_offset();
            let sender = sender.clone();
            let frame_barrier = Arc::clone(&frame_barrier);
            let authority_records = authority_records.clone();
            let semaphore = Arc::clone(&semaphore);
            let video = video.clone();
            let vfilter = vfilter.clone();
            workers.push(thread::spawn(move || {
                if let Err(error) = Self::capture_pipe_stream(
                    PipeCapture {
                        local_only,
                        source_offset,
                        window,
                        width: frame_w,
                        height: frame_h,
                        video,
                        vfilter,
                        authority_records,
                    },
                    &sender,
                    &frame_barrier,
                    &semaphore,
                ) {
                    frame_barrier.cancel();
                    let _ = sender.send(Err(error));
                }
            }));
        }
        drop(sender);

        Ok(PipeExtractStream {
            receiver: Some(receiver),
            workers,
            authority_records,
            frame_barrier,
        })
    }

    fn capture_pipe_stream(
        capture: PipeCapture,
        sender: &SyncSender<anyhow::Result<CaptureFrame>>,
        frame_barrier: &FrameBarrier,
        semaphore: &Semaphore,
    ) -> anyhow::Result<()> {
        let PipeCapture {
            local_only,
            source_offset,
            window,
            width,
            height,
            video,
            vfilter,
            authority_records,
        } = capture;
        let capture_index = window.capture_index();
        let start_s = window.start_s();
        let authority = authority_records.is_some();
        let capture_frames = window.frame_count() as u32;
        let capture_time_s = window.duration_s();
        let capture_frame_rate = window.ffmpeg_frame_rate_arg();
        let frame_size = (width * height * 3) as usize;

        let run_ffmpeg = |use_cuda: bool| -> anyhow::Result<()> {
            ensure!(!frame_barrier.is_cancelled(), "FFmpeg capture stopped");
            let mut cmd = crate::process::ffmpeg_command("ffmpeg", local_only);
            if local_only {
                cmd.args(LOCAL_INPUT);
            }
            if authority {
                cmd.arg("-copyts");
            }
            if use_cuda {
                cmd.arg2("-hwaccel", "cuda");
            }
            let authority_filter = authority.then(|| {
                // Keep original packet PTS in -stats_enc_pre while matching
                // the presentation clock of the ordinary input-side seek.
                let shift = format!("setpts=PTS-({source_offset})");
                match &vfilter {
                    Some(vfilter) => format!("{shift},{vfilter}"),
                    None => shift,
                }
            });
            cmd.arg2("-v", "error")
                .arg2("-threads", FFMPEG_THREADS_PER_CAPTURE)
                .arg2("-ss", start_s)
                .arg2("-t", capture_time_s)
                .arg2("-i", &video)
                .arg2_if(local_only, "-map", "0:V:0")
                .arg2("-r", &capture_frame_rate)
                .arg2("-fps_mode", "cfr")
                .arg2_opt("-vf", authority_filter.as_ref().or(vfilter.as_ref()))
                .arg2("-vframes", capture_frames)
                .arg2("-f", "rawvideo")
                .arg2("-pix_fmt", "rgb24");
            if authority {
                cmd.arg2("-stats_enc_pre", "pipe:2")
                    .arg2("-stats_enc_pre_fmt", "{n} {ni} {ptsi} {tbi}");
            }
            let mut child = cmd
                .arg("-y")
                .arg("pipe:1")
                .stdout(std::process::Stdio::piped())
                .stderr(if local_only {
                    std::process::Stdio::null()
                } else {
                    std::process::Stdio::piped()
                })
                .spawn_piped()
                .with_context(|| {
                    if authority {
                        "decoding failed: could not start instrumented FFmpeg capture"
                    } else {
                        "could not start FFmpeg capture"
                    }
                })?;

            #[cfg(windows)]
            if let Err(error) = frame_barrier.track(&child) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
            let stdout = child.stdout.take().context(if authority {
                "decoding failed: FFmpeg stdout was not piped"
            } else {
                "FFmpeg stdout was not piped"
            })?;
            let stderr_worker = if authority {
                let child_stderr = child
                    .stderr
                    .take()
                    .context("PTS extraction failed: FFmpeg stderr was not piped")?;
                Some(thread::spawn(move || {
                    let mut bytes = Vec::new();
                    BufReader::new(child_stderr)
                        .read_to_end(&mut bytes)
                        .map(|_| bytes)
                }))
            } else {
                None
            };
            let read_frames = move || -> anyhow::Result<Option<usize>> {
                let mut reader = BufReader::new(stdout);
                let mut last_frame = None;
                let mut decoded = 0;
                for frame_index in 0..capture_frames as usize {
                    if frame_index == decoded {
                        let _permit = semaphore.acquire();
                        let mut raw = vec![0; frame_size];
                        match reader.read_exact(&mut raw) {
                            Ok(()) => {
                                let image = RgbImage::from_raw(width, height, raw).context(
                                    if authority {
                                        "decoding failed: FFmpeg emitted an invalid raw RGB frame"
                                    } else {
                                        "FFmpeg emitted an invalid raw RGB frame"
                                    },
                                )?;
                                last_frame = Some(Arc::new(image));
                                decoded += 1;
                            }
                            Err(error) if error.kind() == ErrorKind::UnexpectedEof => {
                                if frame_barrier.is_cancelled() {
                                    return Ok(None);
                                }
                            }
                            Err(error) => {
                                return Err(error).context(if authority {
                                    "decoding failed: could not read FFmpeg RGB output"
                                } else {
                                    "could not read FFmpeg RGB output"
                                });
                            }
                        }
                    }
                    let image = last_frame.as_ref().context(if authority {
                        "decoding failed: FFmpeg produced 0 frames for capture"
                    } else {
                        "FFmpeg produced 0 frames for capture"
                    })?;
                    if !send_pipe_frame(
                        sender,
                        frame_barrier,
                        CaptureFrame {
                            capture_index,
                            animation_index: frame_index,
                            image: Arc::clone(image),
                        },
                    ) {
                        frame_barrier.cancel();
                        return Ok(None);
                    }
                }
                Ok(Some(decoded))
            };
            if local_only {
                crate::process::preview_pipe(
                    &mut child,
                    || frame_barrier.is_cancelled(),
                    read_frames,
                )?;
                return Ok(());
            }
            let read_frames = read_frames();
            if !matches!(read_frames, Ok(Some(_))) {
                let _ = child.kill();
            }
            let (status, stderr) = if let Some(stderr_worker) = stderr_worker {
                let status = child
                    .wait()
                    .context("decoding failed: could not wait for FFmpeg capture")?;
                let stderr = stderr_worker
                    .join()
                    .map_err(|_| anyhow::anyhow!("PTS extraction failed: stderr reader panicked"))?
                    .context("PTS extraction failed: could not read FFmpeg encoder stats")?;
                (status, stderr)
            } else {
                let output = child.wait_with_output()?;
                (output.status, output.stderr)
            };
            let Some(decoded) = read_frames? else {
                return Ok(());
            };
            if authority {
                ensure!(
                    status.success(),
                    "decoding failed: FFmpeg capture exited {:?} (cuda={use_cuda}, ss={start_s}, t={})\nvideo: {}\nstderr: {}",
                    status.code(),
                    capture_time_s,
                    video.display(),
                    String::from_utf8_lossy(&stderr).trim(),
                );
            } else {
                ensure!(
                    status.success(),
                    "ffmpeg capture failed (exit {:?}, cuda={use_cuda}, ss={start_s}, t={})\nvideo: {}\nstderr: {}",
                    status.code(),
                    capture_time_s,
                    video.display(),
                    String::from_utf8_lossy(&stderr).trim(),
                );
            }
            if let Some(authority_records) = &authority_records {
                let selected = window_selections(
                    &String::from_utf8_lossy(&stderr),
                    decoded,
                    capture_frames as usize,
                )?;
                let mut records = authority_records
                    .lock()
                    .map_err(|_| anyhow::anyhow!("PTS extraction failed: record lock poisoned"))?;
                ensure!(
                    records[capture_index].is_none(),
                    "PTS extraction failed: duplicate capture record {capture_index}"
                );
                records[capture_index] = Some(selected);
            }
            Ok(())
        };

        let use_cuda = CUDA_AVAILABLE.load(Ordering::Relaxed);
        if use_cuda {
            match run_ffmpeg(true) {
                Ok(()) => Ok(()),
                Err(_) if !frame_barrier.is_cancelled() => {
                    CUDA_AVAILABLE.store(false, Ordering::Relaxed);
                    run_ffmpeg(false)
                }
                Err(error) => Err(error),
            }
        } else {
            run_ffmpeg(false)
        }
    }
}

/// Only pad observed EOF. Missing stats for real tiles must invalidate the recording.
fn window_selections(
    stats: &str,
    decoded: usize,
    frames: usize,
) -> anyhow::Result<Vec<SourceSelection>> {
    ensure!(
        decoded > 0 && decoded <= frames,
        "invalid window frame count"
    );
    let mut selected = parse_source_frames(stats, decoded)?;
    if decoded < frames {
        let last = selected
            .last()
            .context("missing source for EOF padding")?
            .clone();
        selected.resize(frames, last);
    }
    Ok(selected)
}

pub struct ExtractData {
    pub warnings: Vec<String>,
}

/// "prefix-Ss-F.bmp" template.
///
/// S = seconds. Constant for a given template.
/// F = frames using a ffmpeg/printf `%0nd` style.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OutTemplate {
    pub prefix: String,
    pub seconds: u32,
    second_w: usize,
    frame_w: usize,
}

impl OutTemplate {
    fn new(prefix: impl Into<String>, seconds: u32, max_seconds: u32, max_frames: u32) -> Self {
        let second_w = max_seconds.to_string().len();
        let frame_w = max_frames.to_string().len();
        let mut prefix = prefix.into();
        // try to avoid breaking the ffmpeg output template
        if prefix.contains('%') {
            prefix = prefix.replace('%', "");
        }
        Self {
            prefix,
            seconds,
            second_w,
            frame_w,
        }
    }

    /// Return a string capture file name with the given frame number.
    pub fn with_frame(&self, f: u32) -> String {
        let Self {
            prefix,
            seconds,
            second_w,
            frame_w,
        } = self;
        format!("{prefix}-{seconds:0second_w$}s-{f:0frame_w$}.bmp")
    }
}

impl fmt::Display for OutTemplate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            prefix,
            seconds,
            second_w,
            frame_w,
        } = self;
        write!(f, "{prefix}-{seconds:0second_w$}s-%0{frame_w}d.bmp")
    }
}

// --- Bounded pipe-based extraction ---

static CUDA_AVAILABLE: AtomicBool = AtomicBool::new(false);
// Refuse playlist demuxers as well as external protocols, even for renamed files.
pub(super) const LOCAL_INPUT: [&str; 4] = [
    "-protocol_whitelist",
    "file",
    "-format_whitelist",
    "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,avi",
];
const FFMPEG_THREADS_PER_CAPTURE: u8 = 3;
type AuthorityRecords = Arc<Mutex<Vec<Option<Vec<SourceSelection>>>>>;

#[derive(Clone)]
struct PipeCapture {
    local_only: bool,
    source_offset: i64,
    window: CaptureWindow,
    width: u32,
    height: u32,
    video: PathBuf,
    vfilter: Option<String>,
    authority_records: Option<AuthorityRecords>,
}

pub(crate) struct CaptureAuthority {
    pub capture_index: usize,
    pub frames: Vec<SourceSelection>,
}

pub(crate) struct PipeExtractStream {
    receiver: Option<Receiver<anyhow::Result<CaptureFrame>>>,
    workers: Vec<JoinHandle<()>>,
    authority_records: Option<AuthorityRecords>,
    frame_barrier: Arc<FrameBarrier>,
}

struct FrameBarrier {
    parties: usize,
    state: Mutex<FrameBarrierState>,
    ready: Condvar,
}

#[derive(Default)]
struct FrameBarrierState {
    arrived: usize,
    generation: usize,
    cancelled: bool,
    #[cfg(windows)]
    children: Vec<std::os::windows::io::OwnedHandle>,
}

impl FrameBarrier {
    fn new(parties: usize) -> Self {
        Self {
            parties,
            state: Mutex::new(FrameBarrierState::default()),
            ready: Condvar::new(),
        }
    }

    fn wait(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.cancelled {
            return false;
        }
        let generation = state.generation;
        state.arrived += 1;
        if state.arrived == self.parties {
            state.arrived = 0;
            state.generation += 1;
            self.ready.notify_all();
            return true;
        }
        while !state.cancelled && state.generation == generation {
            state = self.ready.wait(state).unwrap();
        }
        !state.cancelled
    }

    fn cancel(&self) {
        let mut state = self.state.lock().unwrap();
        state.cancelled = true;
        self.ready.notify_all();
    }

    fn is_cancelled(&self) -> bool {
        self.state.lock().unwrap().cancelled
    }

    #[cfg(windows)]
    fn track(&self, child: &std::process::Child) -> anyhow::Result<()> {
        use std::os::windows::io::AsHandle;
        let mut state = self.state.lock().unwrap();
        ensure!(!state.cancelled, "FFmpeg capture stopped");
        state.children.push(child.as_handle().try_clone_to_owned()?);
        Ok(())
    }
}

impl super::CaptureInterrupt for FrameBarrier {
    fn interrupt(&self) {
        let mut state = self.state.lock().unwrap();
        state.cancelled = true;
        self.ready.notify_all();
        #[cfg(windows)]
        {
            let children = std::mem::take(&mut state.children);
            drop(state);
            for child in children {
                crate::process::terminate_child(&child);
            }
        }
    }
}

impl PipeExtractStream {
    pub(super) fn interrupt_handle(&self) -> Arc<dyn super::CaptureInterrupt> {
        self.frame_barrier.clone()
    }
    pub(crate) fn recv(&self) -> anyhow::Result<CaptureFrame> {
        self.receiver
            .as_ref()
            .context("extraction stream has already been closed")?
            .recv()
            .context("extraction stream ended before all frames were produced")?
    }

    pub(crate) fn finish(mut self) -> anyhow::Result<Vec<CaptureAuthority>> {
        self.receiver.take();
        let mut panicked = false;
        for worker in self.workers.drain(..) {
            panicked |= worker.join().is_err();
        }
        ensure!(!panicked, "extraction worker panicked");
        let Some(authority_records) = self.authority_records.take() else {
            return Ok(Vec::new());
        };
        let mut records = authority_records
            .lock()
            .map_err(|_| anyhow::anyhow!("PTS extraction failed: record lock poisoned"))?;
        records
            .iter_mut()
            .enumerate()
            .map(|(capture_index, frames)| {
                Ok(CaptureAuthority {
                    capture_index,
                    frames: frames.take().context(format!(
                        "PTS extraction failed: capture {capture_index} produced no timestamp record"
                    ))?,
                })
            })
            .collect()
    }
}

fn send_pipe_frame(
    sender: &SyncSender<anyhow::Result<CaptureFrame>>,
    frame_barrier: &FrameBarrier,
    frame: CaptureFrame,
) -> bool {
    sender.send(Ok(frame)).is_ok() && frame_barrier.wait()
}

impl Drop for PipeExtractStream {
    fn drop(&mut self) {
        if !self.workers.is_empty() {
            super::CaptureInterrupt::interrupt(self.frame_barrier.as_ref());
        }
        self.receiver.take();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

/// Simple counting semaphore — gate up to `max` concurrent operations.
pub(crate) struct Semaphore {
    permits: Mutex<usize>,
    ready: Condvar,
}

impl Semaphore {
    pub(crate) fn new(max: usize) -> Self {
        Self {
            permits: Mutex::new(max),
            ready: Condvar::new(),
        }
    }

    pub(crate) fn acquire(&self) -> SemaphoreGuard<'_> {
        let mut permits = self.permits.lock().unwrap();
        while *permits == 0 {
            permits = self.ready.wait(permits).unwrap();
        }
        *permits -= 1;
        SemaphoreGuard { semaphore: self }
    }
}

pub(crate) struct SemaphoreGuard<'a> {
    semaphore: &'a Semaphore,
}

impl Drop for SemaphoreGuard<'_> {
    fn drop(&mut self) {
        let mut permits = self.semaphore.permits.lock().unwrap();
        *permits += 1;
        self.semaphore.ready.notify_one();
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::command::CaptureInterrupt;
    use std::{
        process::Stdio,
        time::{Duration, Instant},
    };

    #[test]
    fn interrupt_stops_a_child_waiting_for_input_and_closes_registration() {
        let barrier = FrameBarrier::new(1);
        let mut child = Command::new("cmd.exe")
            .args(["/d", "/q", "/c", "set /p value="])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let _input = child.stdin.take().unwrap();
        barrier.track(&child).unwrap();
        barrier.interrupt();
        let deadline = Instant::now() + Duration::from_secs(2);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("interrupt left a sampling process running");
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert!(!barrier.wait());
        assert!(barrier.track(&child).is_err());
    }
}
