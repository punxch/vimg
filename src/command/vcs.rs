use crate::{
    command::{self, sh_escape_filename},
    process::CommandExt,
};
use anyhow::{Context, ensure};
use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    process::{Child, Stdio},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

/// Create a new contact sheet for a video.
///
/// Extracts capture frames and joins into sheet(s) then encodes into
/// an animated, or static, vcs avif.
#[derive(clap::Parser, Debug, Clone)]
#[group(skip)]
pub struct Vcs {
    /// Number of capture columns in output.
    #[arg(long, short)]
    pub columns: u32,

    /// Output file name. Defaults to input with .avif extension.
    #[arg(long, short)]
    pub output: Option<PathBuf>,

    /// Crf quality level for encoding the output avif.
    #[arg(long, default_value_t = 30)]
    pub avif_crf: u8,

    /// Ffmpeg vcodec to use for encoding the output avif.
    #[arg(long, default_value = "libsvtav1")]
    pub avif_codec: String,

    /// Preset (or "cpu-used" for libaom-av1) for encoding the output avif.
    ///
    /// Default 1 for single-frame, 6 for multi-frame.
    #[arg(long)]
    pub avif_preset: Option<u8>,

    /// Output avif framerate for multi-frame outputs.
    ///
    /// Example: The default 20fps will result in real time playback for
    /// the default args: -f30 -t1500ms (30 frames over a 1.5s duration).
    /// So using 10fps will result in half-time playback for: -f30 -t1500ms.
    #[arg(long, default_value_t = 20.0)]
    pub avif_fps: f32,

    /// Pixel width of each capture inside the grid. Will be scaled preserving aspect.
    ///
    /// Use this or -H (not both).
    #[arg(long, short = 'W', conflicts_with = "capture_height")]
    pub capture_width: Option<u32>,

    /// Pixel height of each capture inside the grid. Will be scaled preserving aspect.
    ///
    /// Use this or -W (not both).
    #[arg(long, short = 'H', conflicts_with = "capture_width", required = true)]
    pub capture_height: Option<u32>,

    #[clap(flatten)]
    pub args: command::Extract,

    /// Keep temporary files.
    #[arg(long, default_value_t = false)]
    pub keep: bool,

    /// Output as webp instead of avif.
    #[arg(long, default_value_t = 0)]
    pub webp: u8,

    /// Print extraction, composition, and encoder phase timings.
    #[arg(long, default_value_t = false)]
    pub profile: bool,

    /// Capture implementation. In-process backends are explicit, feature-on Preview-only options.
    #[arg(long, value_enum, default_value_t = command::DEFAULT_CAPTURE_BACKEND)]
    pub capture_backend: command::CaptureBackendPolicy,

    /// Test-only authority manifest requested by `gridthumb authority record`.
    #[arg(skip)]
    pub(crate) authority_manifest: Option<PathBuf>,
}

/// Publication and cancellation compete for a single transition. Once the
/// completed AVIF is being installed, its manifest must also be finalized.
pub(super) struct PreviewRun {
    #[cfg(all(windows, feature = "in-process-decode"))]
    pub(super) native: Option<super::native_drain::NativeRun>,
    phase: AtomicU8,
    interrupts: Option<Mutex<PreviewInterrupts>>,
    #[cfg(all(test, windows))]
    before_encoder_lock: Option<Box<dyn Fn() + Send + Sync>>,
}

#[derive(Default)]
pub(super) struct PreviewInterrupts {
    capture: Option<Weak<dyn command::CaptureInterrupt>>,
    #[cfg(windows)]
    waiting_encoder: Option<std::os::windows::io::OwnedHandle>,
}

impl PreviewInterrupts {
    pub(super) fn interrupt(self) {
        #[cfg(windows)]
        if let Some(child) = self.waiting_encoder {
            crate::process::terminate_child(&child);
        }
        if let Some(capture) = self.capture.and_then(|handle| handle.upgrade()) {
            capture.interrupt();
        }
    }
}

impl PreviewRun {
    const RENDERING: u8 = 0;
    const CANCELLED: u8 = 1;
    const PUBLISHING: u8 = 2;

    fn standalone() -> Self {
        Self {
            #[cfg(all(windows, feature = "in-process-decode"))]
            native: None,
            phase: AtomicU8::new(Self::RENDERING),
            interrupts: None,
            #[cfg(all(test, windows))]
            before_encoder_lock: None,
        }
    }

    pub(super) fn for_service() -> Self {
        Self {
            interrupts: Some(Mutex::default()),
            ..Self::standalone()
        }
    }

    // Claim cancellation under the queue lock. The caller interrupts the
    // selected attempt after releasing that lock.
    pub(super) fn cancel(&self) -> Option<PreviewInterrupts> {
        let mut interrupts = self.interrupts.as_ref()?.lock().unwrap();
        self.phase
            .compare_exchange(
                Self::RENDERING,
                Self::CANCELLED,
                Ordering::Relaxed,
                Ordering::Relaxed,
            )
            .ok()?;
        #[cfg(all(windows, feature = "in-process-decode"))]
        if let Some(run) = &self.native {
            run.cancel();
        }
        Some(std::mem::take(&mut *interrupts))
    }

    fn attach_capture(
        &self,
        handle: Option<Arc<dyn command::CaptureInterrupt>>,
    ) -> anyhow::Result<()> {
        if let Some(registry) = &self.interrupts {
            let mut interrupts = registry.lock().unwrap();
            self.checkpoint()?;
            interrupts.capture = handle.as_ref().map(Arc::downgrade);
        }
        Ok(())
    }

    #[cfg(windows)]
    fn lock_encoder_registration<'a>(
        &self,
        registry: &'a Mutex<PreviewInterrupts>,
    ) -> std::sync::MutexGuard<'a, PreviewInterrupts> {
        #[cfg(test)]
        if let Some(before_lock) = &self.before_encoder_lock {
            before_lock();
        }
        registry.lock().unwrap()
    }

    fn wait_for_encoder(&self, child: &mut Child) -> anyhow::Result<std::process::ExitStatus> {
        #[cfg(windows)]
        if let Some(registry) = &self.interrupts {
            use std::os::windows::io::AsHandle;
            {
                let mut interrupts = self.lock_encoder_registration(registry);
                self.checkpoint()?;
                // Register before waiting so a concurrent withdrawal either rejects
                // registration or receives this exact process handle.
                interrupts.waiting_encoder = Some(child.as_handle().try_clone_to_owned()?);
            }
            let status = child.wait();
            registry.lock().unwrap().waiting_encoder.take();
            return Ok(status?);
        }
        Ok(child.wait()?)
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.phase.load(Ordering::Relaxed) == Self::CANCELLED
    }

    fn checkpoint(&self) -> anyhow::Result<()> {
        ensure!(!self.is_cancelled(), "preview cancelled");
        Ok(())
    }

    pub(super) fn begin_publication(&self) -> anyhow::Result<()> {
        self.phase
            .compare_exchange(
                Self::RENDERING,
                Self::PUBLISHING,
                Ordering::Relaxed,
                Ordering::Relaxed,
            )
            .map_err(|_| anyhow::anyhow!("preview cancelled"))?;
        Ok(())
    }
}

impl Vcs {
    pub fn run(self) -> anyhow::Result<()> {
        self.run_with_control(&PreviewRun::standalone())
    }

    pub(super) fn run_with_control(mut self, control: &PreviewRun) -> anyhow::Result<()> {
        control.checkpoint()?;
        let profile = self.profile;
        let authority_manifest = self.authority_manifest.take();
        let total_started = Instant::now();
        let is_jpg = self.output.as_ref().is_some_and(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .map(|ext| ext == "jpg" || ext.is_empty())
                .unwrap_or(false)
        });
        let is_webp = self.webp != 0;
        ensure!(
            !is_jpg || (self.args.capture_frames.unwrap_or(1) == 1),
            "jpg output only supported for single-frame captures"
        );
        if is_jpg {
            self.args.capture_frames = Some(1);
        }

        let parent_dir = self
            .args
            .output_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from("."));

        self.args.capture_frames = self.args.capture_frames.or(Some(30));
        ensure_in_process_preview_profile(&self, is_jpg, is_webp)?;

        let file_prefix = self.args.video.with_extension("");
        let file_prefix = file_prefix
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .replace('%', "");

        let suffix = if is_jpg {
            "jpg"
        } else if is_webp {
            "webp"
        } else {
            "avif"
        };
        let out_file = self.output.take().unwrap_or_else(|| {
            let mut output = parent_dir;
            output.push(format!("{file_prefix}.{suffix}"));
            output
        });
        let _authority_publication_lock = authority_manifest
            .as_ref()
            .map(|manifest| command::AuthorityPublicationLock::acquire(manifest, &out_file))
            .transpose()?;

        let spinner = indicatif::ProgressBar::new_spinner().with_style(
            indicatif::ProgressStyle::default_spinner()
                .template("{spinner:.cyan.bold} {elapsed_precise:.bold} {msg}")?,
        );
        spinner.enable_steady_tick(Duration::from_millis(100));

        let setup_started = Instant::now();
        let capture = command::Capture::plan(
            &self.args,
            self.capture_height,
            self.capture_width,
            cfg!(windows) && is_in_process_preview_profile(&self, is_jpg, is_webp),
        )?;
        let plan = capture.capture_plan();
        let labels = plan.labels().to_vec();
        let capture_count = plan.capture_count();
        let (grid_w, grid_h) = plan.grid_dimensions(self.columns);
        let capture_frames = plan.capture_frames();
        let (capture_width, capture_height) = plan.frame_dimensions();
        let setup_elapsed = setup_started.elapsed();
        let out_parent = out_file
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        fs::create_dir_all(out_parent)?;
        let attempt_context = VcsAttemptContext {
            control,
            authority_manifest: authority_manifest.as_deref(),
            spinner: &spinner,
            out_parent,
            file_prefix: if self.args.local_only {
                "grid"
            } else {
                &file_prefix
            },
            suffix,
            is_jpg,
            is_webp,
            labels: &labels,
            profile,
        };

        let selected = execute_vcs_backend_candidates(&self, &capture, |backend| {
            let attempt_started = Instant::now();
            let run =
                |windows| run_vcs_attempt(&self, &capture, backend, windows, &attempt_context);
            let result = if backend == command::CaptureBackendPolicy::Ffmpeg
                && is_in_process_preview_profile(&self, is_jpg, is_webp)
                && plan.can_share_decode(profile)
            {
                if profile {
                    eprintln!(
                        "[profile] ffmpeg shared decode windows={}",
                        plan.windows().len()
                    );
                }
                match run(command::FfmpegWindows::Shared) {
                    Err(command::CaptureAttemptError::Backend(error)) => {
                        control
                            .checkpoint()
                            .map_err(command::CaptureAttemptError::fatal)?;
                        if profile {
                            eprintln!(
                                "[profile] shared decode failed: {error}; retrying separate windows"
                            );
                        }
                        run(command::FfmpegWindows::Separate)
                    }
                    result => result,
                }
            } else {
                run(command::FfmpegWindows::Separate)
            };
            control
                .checkpoint()
                .map_err(command::CaptureAttemptError::fatal)?;
            if profile {
                report_attempt_profile(backend, attempt_started.elapsed(), &result);
            }
            result
        })?;
        for failure in &selected.failures {
            eprintln!("capture fallback: {failure}; retrying the next backend");
        }
        eprintln!(
            "capture selected backend={}",
            selected.value.capture_completion.diagnostics.backend
        );
        for unavailable in &selected.skipped {
            eprintln!("capture fallback: {unavailable}; skipping unavailable backend");
        }
        let mut attempt = selected.value;
        if std::env::var("GT_PROTO_SKIP_ENCODE").is_ok_and(|value| value == "1") {
            // Skip output publication; capture-only mode leaves no temp file.
            return Ok(());
        }
        let capture_diagnostics = attempt.capture_completion.diagnostics;
        let capture_backend = capture_diagnostics.backend;
        let stream_timings = attempt.stream_timings;
        let encoder_tail = attempt.encoder_tail;
        let prepared_authority = if let Some(mut authority) = attempt.authority.take() {
            for capture in attempt.capture_completion.authority {
                for slot in plan.slots_for_window(capture.capture_index) {
                    for (animation_index, source) in capture.frames.iter().enumerate() {
                        authority.record(animation_index, slot, source);
                    }
                }
            }
            Some(authority.prepare(command::AuthorityProfile {
                input: &self.args.video,
                encoded_output: &attempt.temp_output.path,
                output: &out_file,
                columns: self.columns,
                capture_count,
                capture_frames,
                capture_time_s: self.args.capture_time.seconds,
                capture_width,
                capture_height,
                grid_width: grid_w,
                grid_height: grid_h,
                frame_rate: self.avif_fps,
            })?)
        } else {
            None
        };

        #[cfg(all(test, windows, feature = "in-process-decode"))]
        if let Some(gate) = super::native_drain::testing::BEFORE_PUBLISH.take() {
            gate.wait();
        }
        if self.args.local_only {
            control.checkpoint()?;
        } else {
            control.begin_publication()?;
        }
        if let Some(prepared_authority) = prepared_authority {
            let publication = OutputPublication::publish(&attempt.temp_output.path, &out_file)?;
            attempt.temp_output.disarm();
            let published_authority = match prepared_authority.publish() {
                Ok(published_authority) => published_authority,
                Err(error) => {
                    if let Err(rollback_error) = publication.rollback() {
                        return Err(error.context(format!(
                            "structural inspection failed: authority AVIF rollback also failed: {rollback_error:#}"
                        )));
                    }
                    return Err(error);
                }
            };
            publication.commit();
            published_authority.finish();
        } else if let Err(rename_error) = fs::rename(&attempt.temp_output.path, &out_file) {
            // Windows does not replace an existing destination with rename. Both
            // files are in the cache directory, so this fallback never exposes a
            // partially copied AVIF; readers see either the old file or no file.
            if out_file.exists() {
                fs::remove_file(&out_file)?;
                fs::rename(&attempt.temp_output.path, &out_file)?;
            } else {
                return Err(rename_error.into());
            }
            attempt.temp_output.disarm();
        } else {
            attempt.temp_output.disarm();
        }

        spinner.finish();
        if profile {
            eprintln!(
                "[profile] backend={capture_backend} availability={:.3}s backend_setup={:.3}s decode={:.3}s decoded_frames={} preroll_frames={} hardware_transfers={} transfer={:.3}s cleanup={:.3}s plan_setup={:.3}s first_grid={:.3}s frames_before_first_grid={} receive_wait={:.3}s join={:.3}s encoder_write={:.3}s encoder_tail={:.3}s total={:.3}s",
                capture_diagnostics.availability.as_secs_f64(),
                capture_diagnostics.setup.as_secs_f64(),
                capture_diagnostics.metrics.decode.as_secs_f64(),
                capture_diagnostics.metrics.decoded_frames,
                capture_diagnostics.metrics.preroll_frames,
                capture_diagnostics.metrics.hardware_transfers,
                capture_diagnostics.metrics.transfer.as_secs_f64(),
                capture_diagnostics.metrics.cleanup.as_secs_f64(),
                setup_elapsed.as_secs_f64(),
                stream_timings.first_grid.as_secs_f64(),
                stream_timings.frames_before_first_grid,
                stream_timings.receive_wait.as_secs_f64(),
                stream_timings.join.as_secs_f64(),
                stream_timings.encoder_write.as_secs_f64(),
                encoder_tail.as_secs_f64(),
                total_started.elapsed().as_secs_f64(),
            );
        }
        Ok(())
    }
}

pub(super) fn execute_vcs_backend_candidates<T>(
    vcs: &Vcs,
    capture: &command::Capture,
    attempt: impl FnMut(command::CaptureBackendPolicy) -> Result<T, command::CaptureAttemptError>,
) -> anyhow::Result<command::BackendSelection<T>> {
    command::execute_backend_candidates(
        vcs.capture_backend,
        capture.candidates(vcs.capture_backend),
        attempt,
    )
}

fn ensure_in_process_preview_profile(vcs: &Vcs, is_jpg: bool, is_webp: bool) -> anyhow::Result<()> {
    ensure_backend_preview_profile(vcs, vcs.capture_backend, is_jpg, is_webp)
}

fn ensure_backend_preview_profile(
    vcs: &Vcs,
    backend: command::CaptureBackendPolicy,
    is_jpg: bool,
    is_webp: bool,
) -> anyhow::Result<()> {
    if !matches!(
        backend,
        command::CaptureBackendPolicy::Libav | command::CaptureBackendPolicy::VideoToolbox
    ) {
        return Ok(());
    }
    ensure!(
        is_in_process_preview_profile(vcs, is_jpg, is_webp),
        "Capture backend {} is unavailable: requires the fixed Preview profile",
        backend.name(),
    );
    Ok(())
}

fn is_in_process_preview_profile(vcs: &Vcs, is_jpg: bool, is_webp: bool) -> bool {
    vcs.columns == 3
        && vcs.capture_height == Some(160)
        && vcs.capture_width.is_none()
        && vcs.args.number == 9
        && vcs.args.capture_frames == Some(30)
        && vcs.args.capture_time.seconds == 1.5
        && vcs.args.vfilter.is_none()
        && vcs.args.ignore_start == command::DurationOrPercent::Seconds(0.0)
        && vcs.args.ignore_end == command::DurationOrPercent::Seconds(0.0)
        && !is_jpg
        && !is_webp
        && vcs.avif_fps == 20.0
        && vcs.avif_crf == 30
        && vcs.avif_codec == "libsvtav1"
        && vcs.avif_preset.is_none()
}

#[derive(Default)]
struct StreamTimings {
    first_grid: Duration,
    frames_before_first_grid: usize,
    receive_wait: Duration,
    join: Duration,
    encoder_write: Duration,
}

struct TempOutputCleanup<'run> {
    path: PathBuf,
    armed: bool,
    #[cfg_attr(not(all(windows, feature = "in-process-decode")), allow(dead_code))]
    owner: Option<&'run PreviewRun>,
}

impl TempOutputCleanup<'_> {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            armed: true,
            owner: None,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    #[cfg(all(windows, feature = "in-process-decode"))]
    fn transfer_to(
        &mut self,
        run: &super::native_drain::NativeRun,
        encoder: Option<std::thread::JoinHandle<anyhow::Result<()>>>,
    ) {
        self.disarm();
        run.retain(super::native_drain::NativeTail {
            encoder,
            temporary: std::mem::take(&mut self.path),
            #[cfg(test)]
            before_remove: super::native_drain::testing::BEFORE_REMOVE.take(),
        });
    }
}

impl Drop for TempOutputCleanup<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // The encoder may already have exited when withdrawal wins the
        // publication race. Its output still belongs to the old reservation.
        #[cfg(all(windows, feature = "in-process-decode"))]
        if let Some(owner) = self.owner
            && owner.is_cancelled()
            && let Some(run) = &owner.native
        {
            self.transfer_to(run, None);
            return;
        }
        let _ = fs::remove_file(&self.path);
    }
}

struct OutputPublication {
    output: PathBuf,
    backup: Option<PathBuf>,
    committed: bool,
}

impl OutputPublication {
    fn publish(temporary: &std::path::Path, output: &std::path::Path) -> anyhow::Result<Self> {
        ensure!(
            !output.is_dir(),
            "structural inspection failed: output path is a directory"
        );
        let backup = output.exists().then(|| {
            output
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."))
                .join(format!(".authority-output.{}.backup", fastrand::u64(..)))
        });
        if let Some(backup) = &backup {
            fs::rename(output, backup)
                .context("structural inspection failed: could not preserve previous AVIF")?;
        }
        if let Err(error) = fs::rename(temporary, output) {
            let publication_error = anyhow::Error::new(error)
                .context("structural inspection failed: could not publish authority AVIF");
            if let Some(backup) = &backup
                && let Err(rollback_error) = fs::rename(backup, output)
            {
                return Err(publication_error.context(format!(
                    "structural inspection failed: AVIF rollback also failed; previous AVIF remains at {}: {rollback_error}",
                    backup.display()
                )));
            }
            return Err(publication_error);
        }
        Ok(Self {
            output: output.to_path_buf(),
            backup,
            committed: false,
        })
    }

    fn commit(mut self) {
        self.committed = true;
        if let Some(backup) = &self.backup
            && let Err(error) = fs::remove_file(backup)
        {
            eprintln!(
                "warning: authority AVIF was published, but backup {} could not be removed: {error}",
                backup.display()
            );
        }
    }

    fn rollback(mut self) -> anyhow::Result<()> {
        self.rollback_in_place()?;
        self.committed = true;
        Ok(())
    }

    fn rollback_in_place(&mut self) -> anyhow::Result<()> {
        if self.output.exists() {
            fs::remove_file(&self.output)
                .context("structural inspection failed: could not remove unpublished AVIF")?;
        }
        if let Some(backup) = &self.backup {
            fs::rename(backup, &self.output).with_context(|| {
                format!(
                    "structural inspection failed: could not restore previous AVIF from {}",
                    backup.display()
                )
            })?;
        }
        Ok(())
    }
}

impl Drop for OutputPublication {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        if let Err(error) = self.rollback_in_place() {
            eprintln!("warning: authority AVIF rollback failed during cleanup: {error:#}");
        }
    }
}

struct VcsAttempt<'run> {
    temp_output: TempOutputCleanup<'run>,
    capture_completion: command::CaptureCompletion,
    stream_timings: StreamTimings,
    encoder_tail: Duration,
    authority: Option<command::AuthorityRecorder>,
}

fn report_attempt_profile(
    backend: command::CaptureBackendPolicy,
    total: Duration,
    result: &Result<VcsAttempt, command::CaptureAttemptError>,
) {
    eprintln!("{}", profile_attempt_line(backend, total, result));
}

fn profile_attempt_line(
    backend: command::CaptureBackendPolicy,
    total: Duration,
    result: &Result<VcsAttempt, command::CaptureAttemptError>,
) -> String {
    let empty_stream = StreamTimings::default();
    let (outcome, capture, stream, encoder_tail) = match result {
        Ok(attempt) => (
            "success",
            attempt.capture_completion.diagnostics,
            &attempt.stream_timings,
            attempt.encoder_tail,
        ),
        Err(error) => (
            "failed",
            error.diagnostics().unwrap_or(command::CaptureDiagnostics {
                backend: backend.name(),
                availability: Duration::ZERO,
                setup: Duration::ZERO,
                metrics: command::CaptureMetrics::default(),
            }),
            &empty_stream,
            Duration::ZERO,
        ),
    };
    format!(
        "[profile] attempt backend={} outcome={outcome} availability={:.3}s backend_setup={:.3}s decode={:.3}s decoded_frames={} preroll_frames={} hardware_transfers={} transfer={:.3}s cleanup={:.3}s first_grid={:.3}s frames_before_first_grid={} receive_wait={:.3}s join={:.3}s encoder_write={:.3}s encoder_tail={:.3}s total={:.3}s",
        capture.backend,
        capture.availability.as_secs_f64(),
        capture.setup.as_secs_f64(),
        capture.metrics.decode.as_secs_f64(),
        capture.metrics.decoded_frames,
        capture.metrics.preroll_frames,
        capture.metrics.hardware_transfers,
        capture.metrics.transfer.as_secs_f64(),
        capture.metrics.cleanup.as_secs_f64(),
        stream.first_grid.as_secs_f64(),
        stream.frames_before_first_grid,
        stream.receive_wait.as_secs_f64(),
        stream.join.as_secs_f64(),
        stream.encoder_write.as_secs_f64(),
        encoder_tail.as_secs_f64(),
        total.as_secs_f64(),
    )
}

struct VcsAttemptContext<'a> {
    control: &'a PreviewRun,
    authority_manifest: Option<&'a std::path::Path>,
    spinner: &'a indicatif::ProgressBar,
    out_parent: &'a std::path::Path,
    file_prefix: &'a str,
    suffix: &'a str,
    is_jpg: bool,
    is_webp: bool,
    labels: &'a [String],
    profile: bool,
}

/// Grid encoding sink: the in-process SVT-AV1 encoder when eligible, else the
/// external ffmpeg subprocess fed with raw RGB over a pipe.
enum GridEncoder<'a> {
    Pending {
        vcs: &'a Vcs,
        output: &'a std::path::Path,
        width: u32,
        height: u32,
    },
    Subprocess(AttemptEncoder),
    #[cfg(feature = "in-process-decode")]
    InProcess(command::InProcessAvifEncoder),
}

impl<'a> GridEncoder<'a> {
    fn new(
        vcs: &'a Vcs,
        output: &'a std::path::Path,
        grid_w: u32,
        grid_h: u32,
        is_jpg: bool,
        is_webp: bool,
        defer_native: bool,
    ) -> Result<Self, command::CaptureAttemptError> {
        #[cfg(test)]
        let defer_native = defer_native && std::env::var_os("GT_BENCH_EAGER_ENCODER").is_none();
        if cfg!(feature = "in-process-decode")
            && defer_native
            && std::env::var_os("GT_SUBPROCESS_ENCODER").is_none()
            && is_in_process_preview_profile(vcs, is_jpg, is_webp)
        {
            // Native seek preroll holds full-resolution decoder buffers. Wait
            // for the first grid before allocating SVT's pools, so those pools
            // do not overlap the initial peak across all capture points.
            return Ok(Self::Pending {
                vcs,
                output,
                width: grid_w,
                height: grid_h,
            });
        }
        Self::start(vcs, output, grid_w, grid_h, is_jpg, is_webp)
    }

    fn start(
        vcs: &Vcs,
        output: &std::path::Path,
        grid_w: u32,
        grid_h: u32,
        is_jpg: bool,
        is_webp: bool,
    ) -> Result<Self, command::CaptureAttemptError> {
        #[cfg(feature = "in-process-decode")]
        if std::env::var_os("GT_SUBPROCESS_ENCODER").is_none()
            && is_in_process_preview_profile(vcs, is_jpg, is_webp)
        {
            // The in-process encoder is verified byte-identical only for the
            // fixed Preview profile (3×3, H160, 9 captures, 30 frames, 1.5s,
            // CRF 30, 20fps, preset 8, no custom filter); any other
            // configuration falls back to the ffmpeg subprocess.
            let preset = vcs.avif_preset.unwrap_or(8);
            match command::InProcessAvifEncoder::start(
                output,
                grid_w,
                grid_h,
                vcs.avif_fps,
                vcs.avif_crf,
                preset,
            ) {
                Ok(encoder) => return Ok(Self::InProcess(encoder)),
                Err(error) => eprintln!(
                    "in-process AVIF encoder unavailable ({error:#}); falling back to ffmpeg subprocess"
                ),
            }
        }
        let child = spawn_attempt_encoder(vcs, output, grid_w, grid_h, is_jpg, is_webp)
            .map_err(command::CaptureAttemptError::fatal)?;
        Ok(Self::Subprocess(AttemptEncoder::new(child)))
    }

    fn write_grid(&mut self, grid: image::RgbImage) -> Result<(), command::CaptureAttemptError> {
        if let Self::Pending {
            vcs,
            output,
            width,
            height,
        } = self
        {
            *self = Self::start(vcs, output, *width, *height, false, false)?;
        }
        match self {
            Self::Pending { .. } => unreachable!("encoder initialized above"),
            Self::Subprocess(encoder) => encoder
                .write_grid(&grid)
                .map_err(command::CaptureAttemptError::fatal),
            #[cfg(feature = "in-process-decode")]
            Self::InProcess(encoder) => encoder
                .write_grid(grid)
                .map_err(command::CaptureAttemptError::fatal),
        }
    }

    fn finish(
        &mut self,
        format: &str,
        control: &PreviewRun,
    ) -> Result<Duration, command::CaptureAttemptError> {
        match self {
            Self::Pending { .. } => Err(command::CaptureAttemptError::fatal(anyhow::anyhow!(
                "cannot finish an encoder before receiving a grid"
            ))),
            Self::Subprocess(encoder) => encoder
                .finish(format, control)
                .map_err(command::CaptureAttemptError::fatal),
            #[cfg(feature = "in-process-decode")]
            Self::InProcess(encoder) => {
                let tail_started = Instant::now();
                encoder
                    .finish()
                    .map_err(command::CaptureAttemptError::fatal)?;
                Ok(tail_started.elapsed())
            }
        }
    }
}

struct AttemptEncoder {
    child: Option<Child>,
    writer: Option<std::io::BufWriter<std::process::ChildStdin>>,
}

impl AttemptEncoder {
    fn new(child: Child) -> Self {
        Self {
            child: Some(child),
            writer: None,
        }
    }

    fn write_grid(&mut self, grid: &image::RgbImage) -> anyhow::Result<()> {
        if self.writer.is_none() {
            let stdin = self
                .child
                .as_mut()
                .context("encoder attempt has already been closed")?
                .stdin
                .take()
                .context("encoder attempt did not expose stdin")?;
            self.writer = Some(std::io::BufWriter::new(stdin));
        }
        std::io::Write::write_all(
            self.writer.as_mut().expect("writer initialized above"),
            grid.as_raw(),
        )?;
        Ok(())
    }

    fn finish(&mut self, format: &str, control: &PreviewRun) -> anyhow::Result<Duration> {
        // Flushing and dropping the writer closes stdin so ffmpeg sees EOF.
        if let Some(mut writer) = self.writer.take() {
            std::io::Write::flush(&mut writer)?;
        }
        let tail_started = Instant::now();
        let child = self
            .child
            .as_mut()
            .context("encoder attempt has already been closed")?;
        let status = control.wait_for_encoder(child)?;
        self.child.take();
        ensure!(status.success(), "ffmpeg convert-to-{format} failed");
        Ok(tail_started.elapsed())
    }
}

impl Drop for AttemptEncoder {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn run_vcs_attempt<'run>(
    vcs: &Vcs,
    capture: &command::Capture,
    backend: command::CaptureBackendPolicy,
    windows: command::FfmpegWindows,
    context: &VcsAttemptContext<'run>,
) -> Result<VcsAttempt<'run>, command::CaptureAttemptError> {
    context
        .control
        .checkpoint()
        .map_err(command::CaptureAttemptError::fatal)?;
    ensure_backend_preview_profile(vcs, backend, context.is_jpg, context.is_webp).map_err(
        |error| command::CaptureBackendFailure::unavailable(backend, "eligibility", error),
    )?;

    context.spinner.set_message("Extracting");
    let stream = capture.start(
        backend,
        windows,
        context.authority_manifest.is_some(),
        || {
            #[cfg(all(windows, feature = "in-process-decode"))]
            if let Some(run) = &context.control.native
                && run.has_previous()
            {
                run.wait_for_previous()?;
            }
            Ok(())
        },
    )?;
    context
        .control
        .attach_capture(stream.interrupt_handle())
        .map_err(command::CaptureAttemptError::fatal)?;
    let plan = stream.plan();
    let (grid_w, grid_h) = plan.grid_dimensions(vcs.columns);
    let nonce = fastrand::u64(..);
    let temporary = context.out_parent.join(format!(
        ".{}.{nonce}.tmp.{}",
        context.file_prefix, context.suffix
    ));
    // A background cleanup error may be read by a client with a different
    // working directory. Resolve the temporary before the encoder creates it.
    #[cfg(all(windows, feature = "in-process-decode"))]
    let temporary = if context.control.native.is_some() && !temporary.is_absolute() {
        std::path::absolute(temporary).map_err(|e| command::CaptureAttemptError::fatal(e.into()))?
    } else {
        temporary
    };
    let temp_output = TempOutputCleanup::new(temporary);
    #[cfg(all(windows, feature = "in-process-decode"))]
    let mut temp_output = temp_output;
    context.spinner.set_message(format!(
        "Encoding {}",
        sh_escape_filename(&temp_output.path)
    ));
    // Prototype bisection (hwaccel-dt branch): GT_PROTO_SKIP_ENCODE=1 runs
    // the capture (decode) stage only, consuming frames without creating the
    // SVT encoder, to attribute per-job working-set retention.
    if std::env::var("GT_PROTO_SKIP_ENCODE").is_ok_and(|value| value == "1") {
        let mut drained = StreamTimings::default();
        loop {
            context
                .control
                .checkpoint()
                .map_err(command::CaptureAttemptError::fatal)?;
            match stream.recv() {
                Ok(_) => drained.frames_before_first_grid += 1,
                Err(_) => break,
            }
        }
        let capture_completion = stream.finish()?;
        return Ok(VcsAttempt {
            temp_output,
            capture_completion,
            stream_timings: drained,
            encoder_tail: Duration::ZERO,
            authority: None,
        });
    }
    if vcs.args.local_only {
        let mut child = spawn_attempt_encoder(
            vcs,
            &temp_output.path,
            grid_w,
            grid_h,
            context.is_jpg,
            context.is_webp,
        )
        .map_err(command::CaptureAttemptError::fatal)?;
        let mut input = child.stdin.take().expect("encoder stdin is piped");
        let mut streamed = None;
        let encoder_status = crate::process::preview_pipe(
            &mut child,
            || context.control.is_cancelled(),
            || {
                streamed = Some(write_stream_frames(
                    &stream,
                    vcs.columns,
                    context,
                    move |grid| {
                        std::io::Write::write_all(&mut input, grid.as_raw())
                            .map_err(|error| command::CaptureAttemptError::fatal(error.into()))
                    },
                    &mut None,
                ));
                Ok(())
            },
        );
        // An empty or truncated input may also make the encoder fail. Preserve
        // the capture error so the entire shared attempt can be retried.
        let stream_timings = streamed.expect("preview_pipe always transfers input")?;
        encoder_status.map_err(command::CaptureAttemptError::fatal)?;
        return Ok(VcsAttempt {
            temp_output,
            capture_completion: stream.finish()?,
            stream_timings,
            encoder_tail: Duration::ZERO,
            authority: None,
        });
    }
    let defer_encoder = backend == command::CaptureBackendPolicy::Libav;
    let mut encoder = GridEncoder::new(
        vcs,
        &temp_output.path,
        grid_w,
        grid_h,
        context.is_jpg,
        context.is_webp,
        defer_encoder,
    )?;
    let mut authority = context
        .authority_manifest
        .map(|path| command::AuthorityRecorder::new(path.to_owned()))
        .transpose()
        .map_err(command::CaptureAttemptError::fatal)?;
    context.spinner.set_message("Joining");
    let stream_timings = write_stream_frames(
        &stream,
        vcs.columns,
        context,
        |grid| encoder.write_grid(grid),
        &mut authority,
    )?;
    #[cfg(all(windows, feature = "in-process-decode"))]
    let native_wait = if backend == command::CaptureBackendPolicy::Libav
        && let Some(run) = &context.control.native
        && let GridEncoder::InProcess(native) = &mut encoder
    {
        temp_output.owner = Some(context.control);
        let started = Instant::now();
        if let Some(thread) = native
            .finish_or_defer(run)
            .map_err(command::CaptureAttemptError::fatal)?
        {
            drop(encoder);
            temp_output.transfer_to(run, Some(thread));
            return Err(command::CaptureAttemptError::fatal(anyhow::anyhow!(
                "preview cancelled"
            )));
        }
        started.elapsed()
    } else {
        Duration::ZERO
    };
    context
        .control
        .checkpoint()
        .map_err(command::CaptureAttemptError::fatal)?;
    let encoder_tail = encoder.finish(
        if context.is_jpg {
            "jpg"
        } else if context.is_webp {
            "webp"
        } else {
            "avif"
        },
        context.control,
    )?;
    #[cfg(all(windows, feature = "in-process-decode"))]
    let encoder_tail = native_wait + encoder_tail;
    let capture_completion = stream.finish()?;

    Ok(VcsAttempt {
        temp_output,
        capture_completion,
        stream_timings,
        encoder_tail,
        authority,
    })
}

fn spawn_attempt_encoder(
    vcs: &Vcs,
    output: &std::path::Path,
    grid_w: u32,
    grid_h: u32,
    is_jpg: bool,
    is_webp: bool,
) -> anyhow::Result<Child> {
    let mut command = crate::process::ffmpeg_command("ffmpeg", vcs.args.local_only);
    if is_jpg {
        command
            .arg2("-f", "rawvideo")
            .arg2("-pix_fmt", "rgb24")
            .arg2("-s", format!("{grid_w}x{grid_h}"))
            .arg2("-r", vcs.avif_fps)
            .arg2("-i", "pipe:0")
            .arg2("-vframes", "1")
            .arg2("-v", "quiet");
    } else if is_webp {
        command
            .arg2("-v", "quiet")
            .arg2("-f", "rawvideo")
            .arg2("-pix_fmt", "rgb24")
            .arg2("-s", format!("{grid_w}x{grid_h}"))
            .arg2("-r", vcs.avif_fps)
            .arg2("-i", "pipe:0")
            .arg2("-lossless", "0")
            .arg2("-loop", "0")
            .arg2("-c:v", "libwebp")
            .arg2("-vf", "cropdetect=24:16:0, crop=iw-2*24:ih-2*16")
            .arg2("-quality", "60")
            .arg2("-compression_level", "2")
            .arg2("-crf", vcs.avif_crf)
            .arg2("-pix_fmt", "yuv420p10le");
    } else {
        command
            .arg2("-v", "error")
            .arg2("-f", "rawvideo")
            .arg2("-pix_fmt", "rgb24")
            .arg2("-s", format!("{grid_w}x{grid_h}"))
            .arg2("-r", vcs.avif_fps)
            .arg2("-i", "pipe:0")
            .arg2("-c:v", &vcs.avif_codec)
            .arg2(
                match vcs.avif_codec.as_str() {
                    "libaom-av1" => "-cpu-used",
                    _ => "-preset",
                },
                vcs.avif_preset.unwrap_or(match vcs.args.capture_frames() {
                    1 => 4,
                    _ => 8,
                }),
            )
            .arg2("-crf", vcs.avif_crf)
            // SVT-AV1 lp (Level of Parallelism) 4: for the fixed Preview
            // profile's short 30-frame encode, auto lp=6 over-parallelizes
            // (PPCS 305 vs 107). lp=4 is ~15% faster end-to-end with
            // byte-identical output (see docs/research/2026-08-01).
            .arg2("-svtav1-params", "lp=4")
            .arg2("-pix_fmt", "yuv420p10le");
    }
    command
        .arg("-y")
        .arg(output)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn_piped()
        .map_err(Into::into)
}

fn write_stream_frames(
    stream: &command::CaptureStream,
    columns: u32,
    context: &VcsAttemptContext,
    mut write_grid: impl FnMut(image::RgbImage) -> Result<(), command::CaptureAttemptError>,
    authority: &mut Option<command::AuthorityRecorder>,
) -> Result<StreamTimings, command::CaptureAttemptError> {
    let started = Instant::now();
    let mut timings = StreamTimings::default();
    let profile = context.profile;
    let plan = stream.plan();
    let join_started = profile.then(Instant::now);
    let joiner = command::MemoryJoiner::new(
        plan.frame_dimensions(),
        plan.capture_count(),
        columns,
        context.labels,
    )
    .map_err(command::CaptureAttemptError::fatal)?;
    if let Some(join_started) = join_started {
        timings.join += join_started.elapsed();
    }
    let mut pending: BTreeMap<usize, Vec<Option<command::CaptureFrame>>> = BTreeMap::new();
    for expected_frame in 0..plan.capture_frames() {
        while pending
            .get(&expected_frame)
            .is_none_or(|captures| captures.iter().any(Option::is_none))
        {
            context
                .control
                .checkpoint()
                .map_err(command::CaptureAttemptError::fatal)?;
            let receive_started = profile.then(Instant::now);
            let frame = stream.recv()?;
            if expected_frame == 0 {
                timings.frames_before_first_grid += 1;
            }
            if let Some(receive_started) = receive_started {
                timings.receive_wait += receive_started.elapsed();
            }
            if frame.animation_index < expected_frame
                || frame.animation_index >= plan.capture_frames()
            {
                return Err(stream
                    .attempt_failure(
                        "validation",
                        anyhow::anyhow!(
                            "extraction emitted an out-of-order frame {} while waiting for {expected_frame}",
                            frame.animation_index,
                        ),
                    )
                    .into());
            }
            if frame.capture_index >= plan.windows().len() {
                return Err(stream
                    .attempt_failure(
                        "validation",
                        anyhow::anyhow!(
                            "extraction emitted an invalid capture index {}",
                            frame.capture_index,
                        ),
                    )
                    .into());
            }
            let captures = pending
                .entry(frame.animation_index)
                .or_insert_with(|| (0..plan.windows().len()).map(|_| None).collect());
            if captures[frame.capture_index].is_some() {
                return Err(stream
                    .attempt_failure(
                        "validation",
                        anyhow::anyhow!(
                            "extraction emitted a duplicate frame for capture {} index {}",
                            frame.capture_index,
                            frame.animation_index,
                        ),
                    )
                    .into());
            }
            let capture_index = frame.capture_index;
            captures[capture_index] = Some(frame);
        }

        context
            .control
            .checkpoint()
            .map_err(command::CaptureAttemptError::fatal)?;
        let captures = pending.remove(&expected_frame).unwrap();
        let images: Vec<_> = plan
            .slot_windows()
            .iter()
            .map(|&window| {
                captures[window]
                    .as_ref()
                    .expect("complete frame was checked above")
                    .image
                    .as_ref()
            })
            .collect();
        if expected_frame == 0 {
            timings.first_grid = started.elapsed();
        }
        let join_started = profile.then(Instant::now);
        let grid = joiner
            .join(&images)
            .map_err(command::CaptureAttemptError::fatal)?;
        if let Some(join_started) = join_started {
            timings.join += join_started.elapsed();
        }
        if let Some(authority) = authority {
            authority
                .record_grid(expected_frame, &grid)
                .map_err(command::CaptureAttemptError::fatal)?;
        }
        let write_started = profile.then(Instant::now);
        write_grid(grid)?;
        if let Some(write_started) = write_started {
            timings.encoder_write += write_started.elapsed();
        }
    }
    Ok(timings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    #[cfg(all(target_os = "macos", feature = "in-process-decode"))]
    use std::cell::RefCell;
    #[cfg(windows)]
    use std::process::Command;

    #[cfg(feature = "in-process-decode")]
    command::encode::native_test! {
        fn native_encoder_opens_output_only_when_a_grid_is_ready() {
            check_encoder_starts_on_first_grid();
        }
    }

    #[cfg(feature = "in-process-decode")]
    fn check_encoder_starts_on_first_grid() {
        let error_message = |error| match error {
            command::CaptureAttemptError::Fatal(error) => error,
            command::CaptureAttemptError::Backend(error) => anyhow::anyhow!("{error}"),
        };
        let mut vcs =
            Vcs::try_parse_from(["gridthumb", "-c3", "-H160", "-n9", "input.mkv"]).unwrap();
        vcs.args.capture_frames = Some(30);
        let output = TempOutputCleanup::new(std::env::temp_dir().join(format!(
            "gridthumb-deferred-encoder-{}.avif",
            fastrand::u64(..)
        )));
        let mut encoder = GridEncoder::new(&vcs, &output.path, 64, 64, false, false, true)
            .map_err(error_message)
            .unwrap();
        let opened_before_grid = output.path.exists();
        for index in 0..30 {
            let grid = image::RgbImage::from_fn(64, 64, |x, y| {
                image::Rgb([(x + index) as u8, (y + index) as u8, (x + y) as u8])
            });
            encoder.write_grid(grid).map_err(error_message).unwrap();
            assert!(output.path.exists());
        }
        encoder
            .finish("avif", &PreviewRun::standalone())
            .map_err(error_message)
            .unwrap();
        assert!(fs::metadata(&output.path).unwrap().len() > 0);
        assert!(
            !opened_before_grid,
            "encoder was opened before a grid was ready"
        );
    }

    #[cfg(all(target_os = "macos", feature = "in-process-decode"))]
    fn preview_auto_vcs() -> Vcs {
        let mut vcs = Vcs::try_parse_from([
            "gridthumb",
            "--capture-backend",
            "auto",
            "-c3",
            "-H160",
            "-n9",
            "input.mkv",
        ])
        .unwrap();
        vcs.args.capture_frames = Some(30);
        vcs.args.media = Some(command::MediaDescriptor {
            timing: Default::default(),
            duration_s: Some(18.0),
            width: Some(1920),
            height: Some(1080),
            codec: Some("h264".to_owned()),
            source_time_base: Some(crate::command::frame_schedule::Rational::new(1, 1_000)),
        });
        vcs
    }

    #[test]
    fn in_process_backends_require_the_fixed_preview_encoding_profile() {
        let mut vcs =
            Vcs::try_parse_from(["gridthumb", "-c3", "-H160", "-n9", "input.mkv"]).unwrap();
        vcs.args.capture_frames = Some(30);
        vcs.capture_backend = command::CaptureBackendPolicy::Libav;

        assert!(ensure_in_process_preview_profile(&vcs, false, false).is_ok());

        vcs.avif_crf = 31;
        assert_eq!(
            ensure_in_process_preview_profile(&vcs, false, false)
                .unwrap_err()
                .to_string(),
            "Capture backend libav is unavailable: requires the fixed Preview profile"
        );

        vcs.capture_backend = command::CaptureBackendPolicy::VideoToolbox;
        assert_eq!(
            ensure_in_process_preview_profile(&vcs, false, false)
                .unwrap_err()
                .to_string(),
            "Capture backend videotoolbox is unavailable: requires the fixed Preview profile"
        );
    }

    #[test]
    fn direct_vcs_skips_in_process_candidates_for_a_non_preview_profile() {
        let mut vcs =
            Vcs::try_parse_from(["gridthumb", "-c3", "-H160", "-n9", "input.mkv"]).unwrap();
        vcs.args.capture_frames = Some(30);
        vcs.avif_crf = 31;

        for backend in [
            command::CaptureBackendPolicy::VideoToolbox,
            command::CaptureBackendPolicy::Libav,
        ] {
            assert_eq!(
                ensure_backend_preview_profile(&vcs, backend, false, false)
                    .unwrap_err()
                    .to_string(),
                format!(
                    "Capture backend {} is unavailable: requires the fixed Preview profile",
                    backend.name()
                )
            );
        }
        assert!(
            ensure_backend_preview_profile(
                &vcs,
                command::CaptureBackendPolicy::Ffmpeg,
                false,
                false,
            )
            .is_ok()
        );
    }

    #[test]
    fn cancellation_and_publication_are_mutually_exclusive() {
        let cancelled = PreviewRun::for_service();
        cancelled.cancel();
        assert!(cancelled.begin_publication().is_err());

        let publishing = PreviewRun::for_service();
        publishing.begin_publication().unwrap();
        publishing.cancel();
        assert!(!publishing.is_cancelled());
    }

    #[cfg(windows)]
    fn gated_encoder_child() -> (
        Child,
        std::process::ChildStdin,
        std::os::windows::io::OwnedHandle,
    ) {
        use std::os::windows::io::AsHandle;
        let mut child = Command::new("cmd.exe")
            .args(["/d", "/q", "/c", "set /p gate= & exit /b 0"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let gate = child.stdin.take().unwrap();
        let observer = child.as_handle().try_clone_to_owned().unwrap();
        assert!(!process_has_exited(&observer), "gated child must be alive");
        (child, gate, observer)
    }

    #[cfg(windows)]
    fn process_has_exited(handle: &std::os::windows::io::OwnedHandle) -> bool {
        use std::os::windows::io::{AsRawHandle, RawHandle};
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn WaitForSingleObject(handle: RawHandle, milliseconds: u32) -> u32;
        }
        const WAIT_OBJECT_0: u32 = 0;
        const WAIT_TIMEOUT: u32 = 258;
        match unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) } {
            WAIT_OBJECT_0 => true,
            WAIT_TIMEOUT => false,
            status => panic!("unexpected process wait status {status}"),
        }
    }

    #[cfg(windows)]
    impl PreviewRun {
        fn encoder_is_registered(&self) -> bool {
            self.interrupts
                .as_ref()
                .is_some_and(|registry| registry.lock().unwrap().waiting_encoder.is_some())
        }

        // Exercise the subprocess finish path with a child whose natural exit
        // is gated by the test. The service tests drive real waiter withdrawals.
        pub(in crate::command) fn with_waiting_encoder(
            &self,
            withdraw: impl FnOnce(),
        ) -> anyhow::Result<()> {
            std::thread::scope(|scope| {
                let (child, gate, observer) = gated_encoder_child();
                let worker = scope.spawn(move || {
                    GridEncoder::Subprocess(AttemptEncoder::new(child))
                        .finish("avif", self)
                        .is_ok()
                });
                let deadline = Instant::now() + Duration::from_secs(5);
                while !self.encoder_is_registered() {
                    assert!(
                        !worker.is_finished() && Instant::now() < deadline,
                        "encoder did not enter wait"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                withdraw();
                if self.is_cancelled() {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !worker.is_finished() {
                        assert!(
                            Instant::now() < deadline,
                            "last withdrawal left the encoder waiting"
                        );
                        std::thread::sleep(Duration::from_millis(1));
                    }
                } else {
                    assert!(
                        !process_has_exited(&observer),
                        "shared encoder exited before its gate opened"
                    );
                }
                drop(gate);
                ensure!(
                    worker.join().unwrap(),
                    "encoder did not finish successfully"
                );
                Ok(())
            })
        }
    }

    #[cfg(windows)]
    #[test]
    fn cancelling_one_run_leaves_another_waiting_encoder_alive() {
        let first = PreviewRun::for_service();
        let second = PreviewRun::for_service();
        let result = first.with_waiting_encoder(|| {
            second
                .with_waiting_encoder(|| first.cancel().unwrap().interrupt())
                .expect("other encoder should exit successfully when its gate opens");
        });
        assert!(first.is_cancelled() && result.is_err());
        assert!(!second.is_cancelled());
        assert!(!second.encoder_is_registered());
    }

    #[cfg(windows)]
    #[test]
    fn standalone_encoder_waits_without_registering_a_handle() {
        let mut run = PreviewRun::standalone();
        run.before_encoder_lock = Some(Box::new(|| panic!("standalone encoder tried to register")));
        let child = Command::new("cmd.exe")
            .args(["/d", "/c", "exit 0"])
            .spawn()
            .unwrap();
        let mut encoder = AttemptEncoder::new(child);
        encoder.finish("avif", &run).unwrap();
    }

    #[cfg(windows)]
    fn assert_rejected_encoder_is_reaped(run: &PreviewRun, during_finish: impl FnOnce()) {
        use std::sync::mpsc;

        std::thread::scope(|scope| {
            let (child, gate, observer) = gated_encoder_child();
            let (done, completion) = mpsc::channel();
            scope.spawn(move || {
                let mut encoder = AttemptEncoder::new(child);
                let result = encoder.finish("avif", run);
                drop(encoder);
                // Check at cleanup return while the child's natural exit is gated.
                let _ = done.send((result, process_has_exited(&observer)));
            });
            during_finish();
            let (result, exited) = completion
                .recv_timeout(Duration::from_secs(5))
                .expect("cancelled worker remained blocked with the child's gate closed");
            assert_eq!(result.unwrap_err().to_string(), "preview cancelled");
            assert!(exited, "encoder cleanup returned before the process exited");
            drop(gate);
        });
        assert!(!run.encoder_is_registered());
    }

    #[cfg(windows)]
    #[test]
    fn cancelled_run_reaps_an_encoder_reaching_wait_late() {
        let run = PreviewRun::for_service();
        run.cancel().unwrap().interrupt();
        assert_rejected_encoder_is_reaped(&run, || {});
    }

    #[cfg(windows)]
    #[test]
    fn withdrawal_wins_while_encoder_registration_is_acquiring_the_lock() {
        use std::sync::mpsc;

        let mut run = PreviewRun::for_service();
        let (arrived, at_lock) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        let resumed = Mutex::new(resumed);
        run.before_encoder_lock = Some(Box::new(move || {
            arrived.send(()).unwrap();
            resumed
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        }));
        assert_rejected_encoder_is_reaped(&run, || {
            at_lock.recv_timeout(Duration::from_secs(5)).unwrap();
            run.cancel().unwrap().interrupt();
            resume.send(()).unwrap();
        });
    }

    #[test]
    fn cancellation_rejects_late_registration_and_only_interrupts_the_current_attempt() {
        #[derive(Default)]
        struct Interrupt(std::sync::atomic::AtomicBool);
        impl command::CaptureInterrupt for Interrupt {
            fn interrupt(&self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }

        let run = PreviewRun::for_service();
        let old = Arc::new(Interrupt::default());
        let current = Arc::new(Interrupt::default());
        run.attach_capture(Some(old.clone())).unwrap();
        run.attach_capture(Some(current.clone())).unwrap();
        run.cancel().unwrap().interrupt();
        assert!(current.0.load(Ordering::Relaxed));
        assert!(!old.0.load(Ordering::Relaxed));
        assert!(run.attach_capture(Some(old)).is_err());
        assert!(run.cancel().is_none());
    }

    #[test]
    fn failed_attempt_profile_keeps_the_full_metric_schema() {
        let diagnostics = command::CaptureDiagnostics {
            backend: "libav",
            availability: Duration::from_millis(10),
            setup: Duration::from_millis(20),
            metrics: command::CaptureMetrics {
                decoded_frames: 42,
                preroll_frames: 12,
                hardware_transfers: 0,
                decode: Duration::from_millis(30),
                transfer: Duration::from_millis(40),
                cleanup: Duration::from_millis(50),
            },
        };
        let error = command::CaptureBackendFailure::attempt(
            command::CaptureBackendPolicy::Libav,
            "decode",
            anyhow::anyhow!("injected decoder failure"),
        )
        .with_diagnostics(diagnostics)
        .into();
        let result: Result<VcsAttempt, command::CaptureAttemptError> = Err(error);

        let line = profile_attempt_line(
            command::CaptureBackendPolicy::Libav,
            Duration::from_millis(60),
            &result,
        );

        for field in [
            "attempt backend=libav",
            "outcome=failed",
            "availability=0.010s",
            "backend_setup=0.020s",
            "decode=0.030s",
            "decoded_frames=42",
            "preroll_frames=12",
            "hardware_transfers=0",
            "transfer=0.040s",
            "cleanup=0.050s",
            "first_grid=0.000s",
            "receive_wait=0.000s",
            "join=0.000s",
            "encoder_write=0.000s",
            "encoder_tail=0.000s",
            "total=0.060s",
        ] {
            assert!(line.contains(field), "missing {field} in {line}");
        }
    }

    #[cfg(all(target_os = "macos", feature = "in-process-decode"))]
    #[test]
    fn direct_vcs_auto_reaches_each_supported_fallback_outcome() {
        for (case, expected_value, expected_started) in [
            (
                0,
                "libav",
                vec![
                    command::CaptureBackendPolicy::VideoToolbox,
                    command::CaptureBackendPolicy::Libav,
                ],
            ),
            (
                1,
                "ffmpeg",
                vec![
                    command::CaptureBackendPolicy::VideoToolbox,
                    command::CaptureBackendPolicy::Libav,
                    command::CaptureBackendPolicy::Ffmpeg,
                ],
            ),
            (
                2,
                "ffmpeg",
                vec![
                    command::CaptureBackendPolicy::VideoToolbox,
                    command::CaptureBackendPolicy::Libav,
                    command::CaptureBackendPolicy::Ffmpeg,
                ],
            ),
        ] {
            let vcs = preview_auto_vcs();
            let capture =
                command::Capture::plan(&vcs.args, vcs.capture_height, vcs.capture_width, false)
                    .unwrap();
            let started = RefCell::new(Vec::new());
            let selected = execute_vcs_backend_candidates(&vcs, &capture, |backend| {
                started.borrow_mut().push(backend);
                match (case, backend) {
                    (0, command::CaptureBackendPolicy::VideoToolbox) => {
                        Err(command::CaptureBackendFailure::attempt(
                            backend,
                            "decode",
                            anyhow::anyhow!("hardware frame transfer failed"),
                        )
                        .into())
                    }
                    (0, command::CaptureBackendPolicy::Libav) => Ok("libav"),
                    (1, command::CaptureBackendPolicy::VideoToolbox)
                    | (1, command::CaptureBackendPolicy::Libav) => {
                        Err(command::CaptureBackendFailure::attempt(
                            backend,
                            "completion",
                            anyhow::anyhow!("injected backend failure"),
                        )
                        .into())
                    }
                    (2, command::CaptureBackendPolicy::VideoToolbox)
                    | (2, command::CaptureBackendPolicy::Libav) => {
                        Err(command::CaptureBackendFailure::unavailable(
                            backend,
                            "eligibility",
                            anyhow::anyhow!("unsupported media capability"),
                        )
                        .into())
                    }
                    (_, command::CaptureBackendPolicy::Ffmpeg) => Ok("ffmpeg"),
                    _ => unreachable!(),
                }
            })
            .unwrap();

            assert_eq!(selected.value, expected_value);
            assert_eq!(started.into_inner(), expected_started);
        }
    }

    #[test]
    fn videotoolbox_uses_the_documented_capture_backend_value() {
        let vcs = Vcs::try_parse_from([
            "gridthumb",
            "--capture-backend",
            "videotoolbox",
            "-c3",
            "-H160",
            "-n9",
            "input.mkv",
        ])
        .unwrap();

        assert_eq!(
            vcs.capture_backend,
            command::CaptureBackendPolicy::VideoToolbox
        );
    }

    #[test]
    #[ignore = "requires ffmpeg with libsvtav1"]
    fn short_video_track_retries_the_whole_preview_without_leaving_partial_output() {
        let root = temporary_test_dir("shared-fallback");
        let render = |name: &str, timing| {
            let mut vcs = Vcs::try_parse_from([
                "gridthumb",
                "--capture-backend",
                "ffmpeg",
                "-c3",
                "-H160",
                "-n9",
                "tests/fixtures/preview-drain.mkv",
            ])
            .unwrap();
            // Simulate a longer audio track. The final window has only 20
            // video frames and needs the separate decoder's EOF padding.
            vcs.args.media = Some(command::MediaDescriptor {
                timing,
                duration_s: Some(2.5),
                width: Some(32),
                height: Some(32),
                codec: Some("h264".into()),
                source_time_base: Some(command::frame_schedule::Rational::new(1, 1000)),
            });
            vcs.args.local_only = true;
            vcs.args.video = std::path::absolute(&vcs.args.video).unwrap();
            let output = root.join(name);
            vcs.output = Some(output.clone());
            vcs.run().unwrap();
            fs::read(output).unwrap()
        };
        let reference = render("separate.avif", Default::default());
        let retried = render(
            "retried.avif",
            command::MediaTiming::from_probe(Some("0"), Some("0")),
        );
        assert!(!reference.is_empty() && reference == retried);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn uncommitted_output_publication_restores_previous_output() {
        let root = temporary_test_dir("output-rollback");
        let output = root.join("output.avif");
        let temporary = root.join("temporary.avif");
        fs::write(&output, b"old").unwrap();
        fs::write(&temporary, b"new").unwrap();

        let publication = OutputPublication::publish(&temporary, &output).unwrap();
        assert_eq!(fs::read(&output).unwrap(), b"new");
        drop(publication);

        assert_eq!(fs::read(&output).unwrap(), b"old");
        assert!(!temporary.exists());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn committed_output_publication_keeps_new_output() {
        let root = temporary_test_dir("output-commit");
        let output = root.join("output.avif");
        let temporary = root.join("temporary.avif");
        fs::write(&output, b"old").unwrap();
        fs::write(&temporary, b"new").unwrap();

        OutputPublication::publish(&temporary, &output)
            .unwrap()
            .commit();

        assert_eq!(fs::read(&output).unwrap(), b"new");
        assert!(!temporary.exists());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    fn temporary_test_dir(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("gridthumb-{label}-{}", fastrand::u64(..)));
        fs::create_dir(&path).unwrap();
        path
    }
}
