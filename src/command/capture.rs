//! One bounded Capture backend interface for VCS orchestration.

use crate::command::{
    CaptureAuthority, Extract, PipeExtractStream,
    frame_schedule::{CaptureWindow, FrameSchedule, Rational},
    label,
};
use anyhow::{Context, ensure};
use image::RgbImage;
use std::{
    fmt,
    sync::Arc,
    time::{Duration, Instant},
};

/// 0 means unbounded — the effective limit is the capture count.
const fn effective_concurrency(requested: usize, capture_count: usize) -> usize {
    if requested == 0 || requested > capture_count {
        capture_count
    } else {
        requested
    }
}

/// Normalized shared inputs for one Capture attempt.
pub(crate) struct CapturePlan {
    pub(super) local_only: bool,
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "future Capture backends reuse normalized media without probing again"
        )
    )]
    media: MediaProperties,
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "future Capture backends consume materialized schedules from the shared plan"
        )
    )]
    schedules: Vec<FrameSchedule>,
    video: std::path::PathBuf,
    vfilter: Option<String>,
    #[cfg_attr(
        not(feature = "in-process-decode"),
        allow(
            dead_code,
            reason = "only the optional libav backend distinguishes custom filters from planned scaling"
        )
    )]
    has_custom_video_filter: bool,
    windows: Vec<CaptureWindow>,
    /// Ordered grid slots index the physical windows shared by all backends.
    slot_windows: Vec<usize>,
    frame_width: u32,
    frame_height: u32,
    labels: Vec<String>,
    /// Maximum number of concurrent physical windows.
    concurrency: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MediaProperties {
    pub(crate) timing: MediaTiming,
    pub(crate) duration_s: f32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) codec: String,
    pub(crate) source_time_base: Rational,
}

/// Only a locally probed, unambiguous stream can share the FFmpeg input.
/// The video track can start later than the container (e.g. leading audio).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct MediaTiming {
    pub(crate) container_us: Option<i64>,
    pub(crate) video_us: Option<i64>,
}

impl MediaTiming {
    pub(crate) fn from_probe(container: Option<&str>, video: Option<&str>) -> Self {
        let parse = |value: &str| super::frame_schedule::timestamp_us(value).ok();
        Self {
            container_us: container.and_then(parse),
            video_us: video.and_then(parse),
        }
    }

    pub(crate) fn known(self) -> bool {
        self.container_us.is_some() && self.video_us.is_some()
    }

    pub(crate) fn shifted(self) -> bool {
        self.container_us != Some(0) || self.video_us != Some(0)
    }
}

impl CapturePlan {
    fn from_extract(
        extract: &Extract,
        capture_height: Option<u32>,
        capture_width: Option<u32>,
        reuse_windows: bool,
    ) -> anyhow::Result<Self> {
        let media = media_properties(extract)?;
        let video_duration_s = media.duration_s;
        let (frame_width, frame_height) =
            scaled_dimensions(media.width, media.height, capture_height, capture_width);
        let vfilter = match (
            extract.vfilter.clone(),
            scale_filter(capture_height, capture_width),
        ) {
            (Some(filter), Some(scale)) => Some(format!("{filter},{scale}")),
            (filter, scale) => filter.or(scale),
        };
        let available_duration_s = video_duration_s
            - extract.ignore_start.to_secs(video_duration_s)
            - extract.ignore_end.to_secs(video_duration_s);
        ensure!(
            available_duration_s > 0.0,
            "invalid negative video duration minus offsets"
        );
        let capture_frames = extract.capture_frames() as usize;
        let interval = available_duration_s / extract.number as f32;
        let mut windows: Vec<CaptureWindow> = Vec::new();
        let mut slot_windows = Vec::new();
        let mut labels = Vec::new();
        for slot in 0..extract.number {
            let start_s = extract.ignore_start.to_secs(video_duration_s)
                + interval * 0.5
                + interval * slot as f32;
            let start_s = start_s.min(video_duration_s - extract.capture_time.seconds);
            // Starts are ordered. Duration, output rate and frame count are
            // common to the plan, so equal starts describe identical windows.
            if !reuse_windows || windows.last().is_none_or(|w| w.start_s() != start_s) {
                windows.push(CaptureWindow::new(
                    windows.len(),
                    start_s,
                    extract.capture_time.seconds,
                    capture_frames,
                )?);
            }
            slot_windows.push(windows.len() - 1);
            labels.push(label::seconds_text(start_s as u32));
        }
        let schedules = windows
            .iter()
            .map(|window| {
                window.schedule_at(
                    media.source_time_base,
                    media.timing.container_us.unwrap_or(0),
                )
            })
            .collect::<anyhow::Result<Vec<_>>>()?;

        let concurrency = effective_concurrency(extract.threads, windows.len());
        Ok(Self {
            local_only: extract.local_only,
            media,
            schedules,
            video: extract.video.clone(),
            vfilter,
            has_custom_video_filter: extract.vfilter.is_some(),
            windows,
            slot_windows,
            frame_width,
            frame_height,
            labels,
            concurrency,
        })
    }

    pub(crate) fn capture_count(&self) -> usize {
        self.slot_windows.len()
    }

    pub(crate) fn slot_windows(&self) -> &[usize] {
        &self.slot_windows
    }

    pub(crate) fn slots_for_window(&self, window: usize) -> std::ops::Range<usize> {
        self.slot_windows.partition_point(|&w| w < window)
            ..self.slot_windows.partition_point(|&w| w <= window)
    }

    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "future Capture backends inspect normalized media from the shared plan"
        )
    )]
    pub(crate) fn media(&self) -> &MediaProperties {
        &self.media
    }

    pub(crate) fn capture_frames(&self) -> usize {
        self.windows
            .first()
            .map_or(0, |window| window.frame_count())
    }

    pub(crate) const fn frame_dimensions(&self) -> (u32, u32) {
        (self.frame_width, self.frame_height)
    }

    pub(crate) fn grid_dimensions(&self, columns: u32) -> (u32, u32) {
        let capture_count = self.capture_count() as u32;
        let (rows, columns) = if columns == 0 || capture_count <= columns {
            (1, capture_count)
        } else {
            (capture_count.div_ceil(columns), columns)
        };
        (self.frame_width * columns, self.frame_height * rows)
    }

    pub(crate) fn labels(&self) -> &[String] {
        &self.labels
    }

    pub(crate) fn windows(&self) -> &[CaptureWindow] {
        &self.windows
    }
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "future Capture backends consume materialized schedules from the shared plan"
        )
    )]
    pub(crate) fn schedules(&self) -> &[FrameSchedule] {
        &self.schedules
    }

    pub(crate) fn video(&self) -> &std::path::Path {
        &self.video
    }

    pub(crate) fn vfilter(&self) -> Option<&str> {
        self.vfilter.as_deref()
    }

    /// Effective capture-point concurrency — 0 maps to the capture count.
    pub(crate) fn concurrency(&self) -> usize {
        self.concurrency
    }

    #[cfg_attr(
        not(feature = "in-process-decode"),
        allow(
            dead_code,
            reason = "only the optional libav backend distinguishes custom filters from planned scaling"
        )
    )]
    pub(crate) const fn has_custom_video_filter(&self) -> bool {
        self.has_custom_video_filter
    }

    #[cfg_attr(
        not(feature = "in-process-decode"),
        allow(
            dead_code,
            reason = "only optional in-process Capture backends use the fixed Preview eligibility"
        )
    )]
    pub(crate) fn ensure_in_process_preview_profile(
        &self,
        backend: CaptureBackendPolicy,
    ) -> anyhow::Result<()> {
        let name = backend.name();
        ensure!(
            self.capture_count() == 9,
            "Capture backend {name} is unavailable: requires the fixed Preview profile (9 captures)"
        );
        ensure!(
            self.capture_frames() == 30,
            "Capture backend {name} is unavailable: requires the fixed Preview profile (30 frames)"
        );
        ensure!(
            self.frame_dimensions().1 == 160,
            "Capture backend {name} is unavailable: requires the fixed Preview profile (height 160)"
        );
        ensure!(
            !self.has_custom_video_filter(),
            "Capture backend {name} is unavailable: custom video filters are unsupported"
        );
        ensure!(
            matches!(self.media().codec.as_str(), "h264" | "hevc"),
            "Capture backend {name} is unavailable: only H.264 and HEVC are supported (found {})",
            self.media().codec,
        );
        ensure!(
            self.media().timing.container_us.unwrap_or(0) == 0,
            "Capture backend {name} is unavailable: nonzero container origin requires FFmpeg"
        );
        Ok(())
    }
}

/// The only Capture interface used by VCS orchestration in this stage.
pub(crate) struct Capture {
    plan: CapturePlan,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureBackendPolicy {
    Auto,
    Ffmpeg,
    Libav,
    #[value(name = "videotoolbox")]
    VideoToolbox,
}

impl Default for CaptureBackendPolicy {
    fn default() -> Self {
        DEFAULT_CAPTURE_BACKEND
    }
}

/// Default capture backend. On non-macOS this is `auto`, which prefers the
/// in-process libav decoder and falls back to the ffmpeg subprocess when the
/// fixed Preview profile is not met or decoding is unavailable. macOS keeps
/// `ffmpeg` to preserve the recorded VideoToolbox promotion-gate decision
/// (default stays ffmpeg). Without the `in-process-decode` feature, `auto`
/// already resolves to the ffmpeg subprocess only.
#[cfg(target_os = "macos")]
pub const DEFAULT_CAPTURE_BACKEND: CaptureBackendPolicy = CaptureBackendPolicy::Ffmpeg;
#[cfg(not(target_os = "macos"))]
pub const DEFAULT_CAPTURE_BACKEND: CaptureBackendPolicy = CaptureBackendPolicy::Auto;

impl CaptureBackendPolicy {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ffmpeg => "ffmpeg",
            Self::Libav => "libav",
            Self::VideoToolbox => "videotoolbox",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CaptureFailureClass {
    Unavailable,
    AttemptFailed,
}

#[derive(Debug)]
pub(crate) struct CaptureBackendFailure {
    backend: CaptureBackendPolicy,
    class: CaptureFailureClass,
    phase: &'static str,
    reason: anyhow::Error,
    diagnostics: Option<Box<CaptureDiagnostics>>,
}

impl CaptureBackendFailure {
    pub(crate) fn unavailable(
        backend: CaptureBackendPolicy,
        phase: &'static str,
        reason: anyhow::Error,
    ) -> Self {
        Self {
            backend,
            class: CaptureFailureClass::Unavailable,
            phase,
            reason,
            diagnostics: None,
        }
    }

    pub(crate) fn attempt(
        backend: CaptureBackendPolicy,
        phase: &'static str,
        reason: anyhow::Error,
    ) -> Self {
        Self {
            backend,
            class: CaptureFailureClass::AttemptFailed,
            phase,
            reason,
            diagnostics: None,
        }
    }

    pub(crate) fn with_diagnostics(mut self, diagnostics: CaptureDiagnostics) -> Self {
        self.diagnostics = Some(Box::new(diagnostics));
        self
    }

    pub(crate) const fn class(&self) -> CaptureFailureClass {
        self.class
    }

    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "fallback tests assert the skipped backend without coupling to diagnostics"
        )
    )]
    pub(crate) const fn backend(&self) -> CaptureBackendPolicy {
        self.backend
    }

    pub(crate) fn diagnostics(&self) -> Option<CaptureDiagnostics> {
        self.diagnostics.as_deref().copied()
    }
}

impl fmt::Display for CaptureBackendFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let class = match self.class {
            CaptureFailureClass::Unavailable => "unavailable",
            CaptureFailureClass::AttemptFailed => "attempt failed",
        };
        write!(
            formatter,
            "{} {class} during {}: {}",
            self.backend.name(),
            self.phase,
            self.reason
        )
    }
}

impl std::error::Error for CaptureBackendFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.reason.root_cause())
    }
}

#[derive(Debug)]
pub(crate) struct BackendSelection<T> {
    pub(crate) value: T,
    pub(crate) skipped: Vec<CaptureBackendFailure>,
    pub(crate) failures: Vec<CaptureBackendFailure>,
}

pub(crate) enum CaptureAttemptError {
    Backend(CaptureBackendFailure),
    Fatal(anyhow::Error),
}

impl CaptureAttemptError {
    pub(crate) fn fatal(error: anyhow::Error) -> Self {
        Self::Fatal(error)
    }

    pub(crate) fn diagnostics(&self) -> Option<CaptureDiagnostics> {
        match self {
            Self::Backend(failure) => failure.diagnostics(),
            Self::Fatal(_) => None,
        }
    }
}

impl From<CaptureBackendFailure> for CaptureAttemptError {
    fn from(error: CaptureBackendFailure) -> Self {
        #[cfg(all(windows, feature = "in-process-decode"))]
        if error.reason.is::<super::native_drain::CleanupFailure>() {
            return Self::Fatal(error.reason);
        }
        Self::Backend(error)
    }
}

/// Runs a fresh whole attempt for each eligible automatic candidate. Named
/// policies execute exactly once, preserving their diagnostic value.
pub(crate) fn execute_backend_candidates<T>(
    policy: CaptureBackendPolicy,
    candidates: &[CaptureBackendPolicy],
    mut attempt: impl FnMut(CaptureBackendPolicy) -> Result<T, CaptureAttemptError>,
) -> anyhow::Result<BackendSelection<T>> {
    let automatic = policy == CaptureBackendPolicy::Auto;
    let mut skipped = Vec::new();
    let mut failures = Vec::new();
    for &backend in candidates {
        debug_assert_ne!(backend, CaptureBackendPolicy::Auto);
        match attempt(backend) {
            Ok(value) => {
                return Ok(BackendSelection {
                    value,
                    skipped,
                    failures,
                });
            }
            Err(CaptureAttemptError::Fatal(error)) => return Err(error),
            Err(CaptureAttemptError::Backend(failure))
                if automatic && failure.class() == CaptureFailureClass::Unavailable =>
            {
                skipped.push(failure);
            }
            Err(CaptureAttemptError::Backend(failure)) if automatic => failures.push(failure),
            Err(CaptureAttemptError::Backend(failure)) => return Err(failure.into()),
        }
    }
    let failures = failures
        .iter()
        .map(ToString::to_string)
        .chain(skipped.iter().map(ToString::to_string))
        .collect::<Vec<_>>()
        .join("; ");
    anyhow::bail!("all capture backends failed: {failures}")
}

impl Capture {
    pub(crate) fn plan(
        extract: &Extract,
        capture_height: Option<u32>,
        capture_width: Option<u32>,
        reuse_windows: bool,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            plan: CapturePlan::from_extract(extract, capture_height, capture_width, reuse_windows)?,
        })
    }

    pub(crate) const fn capture_plan(&self) -> &CapturePlan {
        &self.plan
    }

    pub(crate) fn candidates(
        &self,
        policy: CaptureBackendPolicy,
    ) -> &'static [CaptureBackendPolicy] {
        const FFMPEG: &[CaptureBackendPolicy] = &[CaptureBackendPolicy::Ffmpeg];
        const LIBAV: &[CaptureBackendPolicy] = &[CaptureBackendPolicy::Libav];
        const VIDEOTOOLBOX: &[CaptureBackendPolicy] = &[CaptureBackendPolicy::VideoToolbox];
        #[cfg(all(target_os = "macos", feature = "in-process-decode"))]
        const AUTO: &[CaptureBackendPolicy] = &[
            CaptureBackendPolicy::VideoToolbox,
            CaptureBackendPolicy::Libav,
            CaptureBackendPolicy::Ffmpeg,
        ];
        #[cfg(all(not(target_os = "macos"), feature = "in-process-decode"))]
        const AUTO: &[CaptureBackendPolicy] =
            &[CaptureBackendPolicy::Libav, CaptureBackendPolicy::Ffmpeg];
        #[cfg(not(feature = "in-process-decode"))]
        const AUTO: &[CaptureBackendPolicy] = FFMPEG;
        match policy {
            CaptureBackendPolicy::Auto => AUTO,
            CaptureBackendPolicy::Ffmpeg => FFMPEG,
            CaptureBackendPolicy::Libav => LIBAV,
            CaptureBackendPolicy::VideoToolbox => VIDEOTOOLBOX,
        }
    }

    pub(crate) fn start(
        &self,
        policy: CaptureBackendPolicy,
        windows: FfmpegWindows,
        authority: bool,
        wait_for_cleanup: impl Fn() -> anyhow::Result<()>,
    ) -> Result<CaptureStream<'_>, CaptureBackendFailure> {
        let availability_started = Instant::now();
        match policy {
            CaptureBackendPolicy::Libav => libav_availability(&self.plan).map_err(|error| {
                CaptureBackendFailure::unavailable(policy, "eligibility", error)
            })?,
            CaptureBackendPolicy::VideoToolbox => {
                videotoolbox_availability(&self.plan).map_err(|error| {
                    CaptureBackendFailure::unavailable(policy, "eligibility", error)
                })?
            }
            CaptureBackendPolicy::Ffmpeg => {}
            CaptureBackendPolicy::Auto => {
                return Err(CaptureBackendFailure::unavailable(
                    policy,
                    "selection",
                    anyhow::anyhow!("auto must be run through whole-attempt fallback"),
                ));
            }
        }
        let availability = availability_started.elapsed();
        let setup_started = Instant::now();
        if policy != CaptureBackendPolicy::Libav {
            wait_for_cleanup()
                .map_err(|error| CaptureBackendFailure::attempt(policy, "cleanup", error))?;
        }
        let inner: Box<dyn CaptureAttempt> = match policy {
            CaptureBackendPolicy::Ffmpeg => windows
                .start(&self.plan, authority)
                .map_err(|error| CaptureBackendFailure::attempt(policy, "setup", error))?,
            CaptureBackendPolicy::Libav => {
                libav_attempt(&self.plan, authority, wait_for_cleanup)
                    .map_err(|error| CaptureBackendFailure::attempt(policy, "setup", error))?
            }
            CaptureBackendPolicy::VideoToolbox => videotoolbox_attempt(&self.plan, authority)
                .map_err(|error| CaptureBackendFailure::attempt(policy, "setup", error))?,
            CaptureBackendPolicy::Auto => unreachable!("auto was rejected before setup"),
        };
        Ok(CaptureStream {
            inner,
            plan: &self.plan,
            backend: policy,
            availability,
            setup: setup_started.elapsed(),
        })
    }
}

#[cfg(feature = "in-process-decode")]
fn libav_availability(plan: &CapturePlan) -> anyhow::Result<()> {
    crate::command::libav::availability(plan)
}

#[cfg(not(feature = "in-process-decode"))]
fn libav_availability(_: &CapturePlan) -> anyhow::Result<()> {
    anyhow::bail!("rebuild with --features in-process-decode")
}

#[cfg(feature = "in-process-decode")]
fn libav_attempt(
    plan: &CapturePlan,
    authority: bool,
    wait_for_cleanup: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<Box<dyn CaptureAttempt>> {
    crate::command::libav::start(plan, authority, wait_for_cleanup)
}

#[cfg(not(feature = "in-process-decode"))]
fn libav_attempt(
    _: &CapturePlan,
    _: bool,
    _: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<Box<dyn CaptureAttempt>> {
    anyhow::bail!("Capture backend libav is unavailable: rebuild with --features in-process-decode")
}

#[cfg(all(target_os = "macos", feature = "in-process-decode"))]
fn videotoolbox_availability(plan: &CapturePlan) -> anyhow::Result<()> {
    crate::command::videotoolbox::availability(plan)
}

#[cfg(not(all(target_os = "macos", feature = "in-process-decode")))]
fn videotoolbox_availability(_: &CapturePlan) -> anyhow::Result<()> {
    anyhow::bail!("requires macOS and --features in-process-decode")
}

#[cfg(all(target_os = "macos", feature = "in-process-decode"))]
fn videotoolbox_attempt(
    plan: &CapturePlan,
    authority: bool,
) -> anyhow::Result<Box<dyn CaptureAttempt>> {
    crate::command::videotoolbox::start(plan, authority)
}

#[cfg(not(all(target_os = "macos", feature = "in-process-decode")))]
fn videotoolbox_attempt(_: &CapturePlan, _: bool) -> anyhow::Result<Box<dyn CaptureAttempt>> {
    anyhow::bail!("requires macOS and --features in-process-decode")
}

trait CaptureBackend {
    fn start(&self, plan: &CapturePlan, authority: bool)
    -> anyhow::Result<Box<dyn CaptureAttempt>>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FfmpegWindows {
    Separate,
    Shared,
}

impl CaptureBackend for FfmpegWindows {
    fn start(
        &self,
        plan: &CapturePlan,
        authority: bool,
    ) -> anyhow::Result<Box<dyn CaptureAttempt>> {
        Ok(Box::new(FfmpegCaptureAttempt {
            inner: match self {
                Self::Separate => Extract::stream_pipe(plan, authority)?,
                Self::Shared => Extract::stream_shared(plan, authority)?,
            },
        }))
    }
}

/// Bounded ordered frames supplied by the selected Capture backend.
pub(crate) struct CaptureStream<'plan> {
    inner: Box<dyn CaptureAttempt>,
    plan: &'plan CapturePlan,
    backend: CaptureBackendPolicy,
    availability: Duration,
    setup: Duration,
}

pub(crate) struct CaptureFrame {
    pub(crate) capture_index: usize,
    pub(crate) animation_index: usize,
    pub(crate) image: Arc<RgbImage>,
}

pub(crate) struct CaptureCompletion {
    pub(crate) authority: Vec<CaptureAuthority>,
    pub(crate) diagnostics: CaptureDiagnostics,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct CaptureMetrics {
    pub(crate) decoded_frames: usize,
    pub(crate) preroll_frames: usize,
    pub(crate) hardware_transfers: usize,
    pub(crate) decode: Duration,
    pub(crate) transfer: Duration,
    pub(crate) cleanup: Duration,
}

impl CaptureMetrics {
    #[cfg_attr(
        not(feature = "in-process-decode"),
        allow(
            dead_code,
            reason = "only in-process decoder workers report aggregate metrics"
        )
    )]
    pub(crate) fn include_worker(&mut self, worker: Self) {
        self.decoded_frames += worker.decoded_frames;
        self.preroll_frames += worker.preroll_frames;
        self.hardware_transfers += worker.hardware_transfers;
        self.decode = self.decode.max(worker.decode);
        self.transfer += worker.transfer;
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CaptureDiagnostics {
    pub(crate) backend: &'static str,
    pub(crate) availability: Duration,
    pub(crate) setup: Duration,
    pub(crate) metrics: CaptureMetrics,
}

pub(crate) trait CaptureInterrupt: Send + Sync {
    fn interrupt(&self);
}

pub(crate) trait CaptureAttempt {
    fn interrupt_handle(&self) -> Option<Arc<dyn CaptureInterrupt>> {
        None
    }
    fn recv(&self) -> anyhow::Result<CaptureFrame>;
    fn finish(self: Box<Self>) -> anyhow::Result<CaptureCompletion>;
}

struct FfmpegCaptureAttempt {
    inner: PipeExtractStream,
}

impl CaptureAttempt for FfmpegCaptureAttempt {
    fn interrupt_handle(&self) -> Option<Arc<dyn CaptureInterrupt>> {
        Some(self.inner.interrupt_handle())
    }

    fn recv(&self) -> anyhow::Result<CaptureFrame> {
        self.inner.recv()
    }

    fn finish(self: Box<Self>) -> anyhow::Result<CaptureCompletion> {
        Ok(CaptureCompletion {
            authority: self.inner.finish()?,
            diagnostics: CaptureDiagnostics {
                backend: "ffmpeg",
                availability: Duration::ZERO,
                setup: Duration::ZERO,
                metrics: CaptureMetrics::default(),
            },
        })
    }
}

impl CaptureStream<'_> {
    pub(super) fn interrupt_handle(&self) -> Option<Arc<dyn CaptureInterrupt>> {
        self.inner.interrupt_handle()
    }

    fn diagnostics(&self) -> CaptureDiagnostics {
        CaptureDiagnostics {
            backend: self.backend.name(),
            availability: self.availability,
            setup: self.setup,
            metrics: CaptureMetrics::default(),
        }
    }

    pub(crate) fn attempt_failure(
        &self,
        phase: &'static str,
        error: anyhow::Error,
    ) -> CaptureBackendFailure {
        CaptureBackendFailure::attempt(self.backend, phase, error)
            .with_diagnostics(self.diagnostics())
    }

    pub(crate) fn recv(&self) -> Result<CaptureFrame, CaptureBackendFailure> {
        self.inner
            .recv()
            .map_err(|error| self.attempt_failure("decode", error))
    }

    pub(crate) fn finish(self) -> Result<CaptureCompletion, CaptureBackendFailure> {
        let cleanup_started = Instant::now();
        let diagnostics = self.diagnostics();
        let mut completion = self.inner.finish().map_err(|error| {
            CaptureBackendFailure::attempt(self.backend, "completion", error)
                .with_diagnostics(diagnostics)
        })?;
        completion.diagnostics.availability = self.availability;
        completion.diagnostics.setup = self.setup;
        completion.diagnostics.metrics.cleanup = cleanup_started.elapsed();
        Ok(completion)
    }

    pub(crate) const fn plan(&self) -> &CapturePlan {
        self.plan
    }
}

/// Optional probe fields shared by the in-process libavformat probe and the
/// ffprobe subprocess fallback.
struct ProbeFields {
    timing: MediaTiming,
    duration_s: Option<f32>,
    width: Option<u32>,
    height: Option<u32>,
    codec: Option<String>,
    source_time_base: Option<Rational>,
}

#[cfg(any(test, feature = "in-process-decode"))]
impl ProbeFields {
    fn complete(&self) -> bool {
        self.duration_s.is_some()
            && self.width.is_some()
            && self.height.is_some()
            && self.codec.is_some()
            && self.source_time_base.is_some()
    }
}

fn probe_video(video: &std::path::Path) -> anyhow::Result<ProbeFields> {
    // In-process libavformat probing avoids the ~0.1s ffprobe subprocess
    // (Windows process + FFmpeg DLL load) on the single-run critical path.
    // It reads the same container headers ffprobe reads; any failure or
    // missing field falls back to the ffprobe subprocess unchanged.
    #[cfg(feature = "in-process-decode")]
    if let Ok(fields) = in_process_probe(video)
        && fields.complete()
    {
        return Ok(fields);
    }
    ffprobe_fields(video)
}

#[cfg(feature = "in-process-decode")]
fn in_process_probe(video: &std::path::Path) -> anyhow::Result<ProbeFields> {
    use ffmpeg_next as ffmpeg;
    use ffmpeg_next::media::Type as MediaType;

    ffmpeg::init().context("initializing software libav")?;
    let input = ffmpeg::format::input(video)?;
    // SAFETY: the open input owns its AVFormatContext.
    let container_start = unsafe { (*input.as_ptr()).start_time };
    let container_us = (container_start != ffmpeg::ffi::AV_NOPTS_VALUE).then_some(container_start);
    let duration = input.duration();
    // Match ffprobe's six-decimal duration string exactly so planned capture
    // windows are identical to the ffprobe fallback.
    let duration_s = (duration > 0)
        .then(|| {
            format!(
                "{:.6}",
                duration as f64 / f64::from(ffmpeg::ffi::AV_TIME_BASE)
            )
            .parse::<f32>()
        })
        .transpose()?;
    let stream = input
        .streams()
        .find(|stream| stream.parameters().medium() == MediaType::Video);
    let Some(stream) = stream else {
        return Ok(ProbeFields {
            timing: MediaTiming {
                container_us,
                video_us: None,
            },
            duration_s,
            width: None,
            height: None,
            codec: None,
            source_time_base: None,
        });
    };
    let parameters = stream.parameters();
    let (width, height) = unsafe {
        // Safe: `parameters` owns the AVCodecParameters; width/height are
        // plain integers initialized by the demuxer's stream header.
        let parameters = parameters.as_ptr();
        ((*parameters).width, (*parameters).height)
    };
    let time_base = stream.time_base();
    // The CLI normally lets FFmpeg choose a video. A mapped shared graph
    // can reproduce that choice unambiguously only for a single video.
    use ffmpeg::Rescale;
    let video_us = (stream.start_time() != ffmpeg::ffi::AV_NOPTS_VALUE
        && input
            .streams()
            .filter(|s| s.parameters().medium() == MediaType::Video)
            .count()
            == 1)
        .then(|| {
            stream
                .start_time()
                .rescale(time_base, ffmpeg::Rational(1, 1_000_000))
        });
    Ok(ProbeFields {
        timing: MediaTiming {
            container_us,
            video_us,
        },
        duration_s,
        width: (width > 0).then_some(width as u32),
        height: (height > 0).then_some(height as u32),
        codec: Some(parameters.id().name().to_owned()),
        source_time_base: Some(Rational::new(
            time_base.numerator(),
            time_base.denominator(),
        )),
    })
}

fn ffprobe_fields(video: &std::path::Path) -> anyhow::Result<ProbeFields> {
    let probe = crate::process::probe_file(video)?;
    let mut videos = probe
        .streams
        .iter()
        .filter(|stream| stream.codec_type.as_deref() == Some("video"));
    let stream = videos.next();
    let source_time_base = stream
        .map(|stream| {
            let (numerator, denominator) = stream
                .time_base
                .split_once('/')
                .context("invalid source time base")?;
            anyhow::Ok(Rational::new(numerator.parse()?, denominator.parse()?))
        })
        .transpose()?;
    Ok(ProbeFields {
        timing: MediaTiming::from_probe(
            probe.format.start_time.as_deref(),
            stream
                .filter(|_| videos.next().is_none())
                .and_then(|s| s.start_time.as_deref()),
        ),
        duration_s: probe
            .format
            .duration
            .as_ref()
            .and_then(|duration| duration.parse::<f32>().ok()),
        width: stream.and_then(|stream| stream.width.map(|width| width as u32)),
        height: stream.and_then(|stream| stream.height.map(|height| height as u32)),
        codec: stream.and_then(|stream| stream.codec_name.clone()),
        source_time_base,
    })
}

fn media_properties(extract: &Extract) -> anyhow::Result<MediaProperties> {
    let descriptor = extract.media.as_ref();
    let needs_probe = descriptor.is_none_or(|media| {
        media.duration_s.is_none()
            || media.width.is_none()
            || media.height.is_none()
            || media.codec.is_none()
            || media.source_time_base.is_none()
    });
    let probe = needs_probe
        .then(|| probe_video(&extract.video))
        .transpose()?;
    let duration_s = descriptor
        .and_then(|media| media.duration_s)
        .or_else(|| probe.as_ref()?.duration_s)
        .context("invalid video duration")?;
    let width = descriptor
        .and_then(|media| media.width)
        .or_else(|| probe.as_ref()?.width)
        .context("no width")?;
    let height = descriptor
        .and_then(|media| media.height)
        .or_else(|| probe.as_ref()?.height)
        .context("no height")?;
    let codec = descriptor
        .and_then(|media| media.codec.clone())
        .or_else(|| probe.as_ref()?.codec.clone())
        .context("selected video stream has no codec")?;
    let source_time_base = descriptor
        .and_then(|media| media.source_time_base)
        .or_else(|| probe.as_ref()?.source_time_base)
        .context("selected video stream has no time base")?;
    Ok(MediaProperties {
        timing: descriptor
            .map(|m| m.timing)
            .or_else(|| probe.as_ref().map(|p| p.timing))
            .unwrap_or_default(),
        duration_s,
        width,
        height,
        codec,
        source_time_base,
    })
}

fn scaled_dimensions(
    original_width: u32,
    original_height: u32,
    target_height: Option<u32>,
    target_width: Option<u32>,
) -> (u32, u32) {
    match (target_width, target_height) {
        (_, Some(height)) => {
            let width =
                ((original_width as f64 * height as f64) / original_height as f64).round() as u32;
            (if width % 2 == 0 { width } else { width + 1 }, height)
        }
        (Some(width), _) => {
            let height =
                ((original_height as f64 * width as f64) / original_width as f64).round() as u32;
            (width, if height % 2 == 0 { height } else { height + 1 })
        }
        _ => (original_width, original_height),
    }
}

fn scale_filter(capture_height: Option<u32>, capture_width: Option<u32>) -> Option<String> {
    capture_height
        .map(|height| format!("scale=-1:{height}:flags=bicubic"))
        .or_else(|| capture_width.map(|width| format!("scale={width}:-1:flags=bicubic")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{DurationOrPercent, Extract, HumanDuration, MediaDescriptor};
    use std::{
        cell::{Cell, RefCell},
        path::PathBuf,
    };

    fn preview_extract(video: impl Into<PathBuf>) -> Extract {
        Extract {
            local_only: false,
            number: 9,
            ignore_start: DurationOrPercent::Seconds(0.0),
            ignore_end: DurationOrPercent::Seconds(0.0),
            capture_frames: Some(30),
            capture_time: HumanDuration { seconds: 1.5 },
            vfilter: None,
            threads: 4,
            output_dir: None,
            video: video.into(),
            media: Some(MediaDescriptor {
                timing: MediaTiming::default(),
                duration_s: Some(18.0),
                width: Some(1920),
                height: Some(1080),
                codec: Some("h264".to_owned()),
                source_time_base: Some(Rational::new(1, 1_000)),
            }),
        }
    }

    #[test]
    fn preview_capture_plan_normalizes_media_windows_dimensions_and_labels_once() {
        let extract = preview_extract("preview.mkv");

        let capture = Capture::plan(&extract, Some(160), None, false).unwrap();
        let plan = capture.capture_plan();

        assert_eq!(plan.capture_count(), 9);
        assert_eq!(plan.capture_frames(), 30);
        assert_eq!(
            plan.media(),
            &MediaProperties {
                timing: MediaTiming::default(),
                duration_s: 18.0,
                width: 1920,
                height: 1080,
                codec: "h264".to_owned(),
                source_time_base: Rational::new(1, 1_000),
            }
        );
        assert_eq!(plan.schedules().len(), 9);
        assert!(plan.schedules().iter().all(|schedule| {
            schedule.source_time_base() == Rational::new(1, 1_000)
                && schedule.frame_count() == 30
                && !schedule.is_complete()
        }));
        assert_eq!(plan.frame_dimensions(), (284, 160));
        assert_eq!(plan.grid_dimensions(3), (852, 480));
        assert_eq!(
            plan.labels(),
            [
                "00:01", "00:03", "00:05", "00:07", "00:09", "00:11", "00:13", "00:15", "00:16"
            ]
        );
    }

    #[test]
    fn shared_decode_requires_known_timing_and_overlapping_windows() {
        assert!(!MediaTiming::from_probe(None, Some("0")).known());
        assert!(!MediaTiming::from_probe(Some("0"), Some("N/A")).known());
        assert!(!MediaTiming::from_probe(Some("0.000000"), Some("0")).shifted());
        let mut extract = preview_extract("preview.MKV");
        let eligible = |input: &Extract| {
            Capture::plan(input, Some(160), None, true)
                .unwrap()
                .capture_plan()
                .can_share_decode(false)
        };
        extract.media.as_mut().unwrap().duration_s = Some(5.0);
        assert!(!eligible(&extract));
        extract.media.as_mut().unwrap().timing =
            MediaTiming::from_probe(Some("0.25"), Some("0.458"));
        let plan = Capture::plan(&extract, Some(160), None, true).unwrap();
        assert!(plan.capture_plan().can_share_decode(false));
        assert_eq!(plan.capture_plan().schedules()[0].source_pts_offset(), 528);
        extract.media.as_mut().unwrap().timing =
            MediaTiming::from_probe(Some("-0.25"), Some("0.017"));
        for (duration, expected) in [
            (1.5, false),
            (1.8, true),
            (5.0, true),
            (6.75, true),
            (7.0, true),
            (9.0, true),
            (12.5, true),
            (13.0, false),
            (13.5, false),
            (15.0, false),
        ] {
            extract.media.as_mut().unwrap().duration_s = Some(duration);
            assert_eq!(eligible(&extract), expected);
        }
        extract.media.as_mut().unwrap().duration_s = Some(4.0);
        extract.media.as_mut().unwrap().codec = Some("hevc".into());
        assert!(eligible(&extract));
        extract.media.as_mut().unwrap().codec = Some("vp9".into());
        assert!(!eligible(&extract));
    }

    #[test]
    fn overlap_routing_depends_on_actual_coverage_and_source_cost() {
        for reuse in [true, false] {
            let choose = |duration, width, height| {
                let mut extract = preview_extract("preview.mp4");
                let media = extract.media.as_mut().unwrap();
                media.duration_s = Some(duration);
                media.width = Some(width);
                media.height = Some(height);
                media.timing = MediaTiming::from_probe(Some("0"), Some("0"));
                Capture::plan(&extract, Some(160), None, reuse)
                    .unwrap()
                    .capture_plan()
                    .can_share_decode(false)
            };
            // 9s: the last two slots coincide. The choice must be independent
            // of whether the platform collapsed them during planning.
            assert!(choose(9.0, 3840, 2160));
            assert!(choose(12.0, 1920, 1080));
            assert!(choose(12.0, 1080, 1920));
            assert!(!choose(12.0, 3840, 2160));
            assert!(!choose(15.0, 640, 360));
        }
    }

    #[test]
    fn exact_window_reuse_keeps_all_grid_slots_and_their_original_starts() {
        for (duration, expected) in [
            (0.8, [0; 9]),
            (1.5, [0; 9]),
            (2.0, [0, 1, 2, 2, 2, 2, 2, 2, 2]),
            (9.0, [0, 1, 2, 3, 4, 5, 6, 7, 7]),
            (10.0, [0, 1, 2, 3, 4, 5, 6, 7, 8]),
        ] {
            let mut extract = preview_extract("preview.mkv");
            extract.media.as_mut().unwrap().duration_s = Some(duration);
            let original = Capture::plan(&extract, Some(160), None, false).unwrap();
            let original = original.capture_plan();
            let shared = Capture::plan(&extract, Some(160), None, true).unwrap();
            let plan = shared.capture_plan();
            assert_eq!(original.slot_windows(), &[0, 1, 2, 3, 4, 5, 6, 7, 8]);
            assert_eq!(plan.slot_windows(), &expected);
            assert_eq!(plan.windows().len(), expected[8] + 1);
            assert_eq!(plan.schedules().len(), plan.windows().len());
            assert_eq!(plan.labels(), original.labels());
            assert_eq!(plan.grid_dimensions(3), (852, 480));
            for (slot, window) in expected.into_iter().enumerate() {
                assert!(plan.slots_for_window(window).contains(&slot));
                assert_eq!(
                    plan.windows()[window].start_s(),
                    original.windows()[slot].start_s()
                );
            }
            if duration < 1.5 {
                assert_eq!(plan.windows()[0].start_s(), duration - 1.5);
            }
        }
    }

    #[test]
    fn auto_skips_unavailable_backends_and_restarts_after_an_attempt_failure() {
        let started = RefCell::new(Vec::new());
        let result = execute_backend_candidates(
            CaptureBackendPolicy::Auto,
            &[CaptureBackendPolicy::Libav, CaptureBackendPolicy::Ffmpeg],
            |backend| {
                started.borrow_mut().push(backend);
                match backend {
                    CaptureBackendPolicy::Libav => Err(CaptureBackendFailure::unavailable(
                        backend,
                        "eligibility",
                        anyhow::anyhow!("unsupported profile"),
                    )
                    .into()),
                    CaptureBackendPolicy::Ffmpeg => Ok("ffmpeg"),
                    _ => unreachable!(),
                }
            },
        )
        .unwrap();

        assert_eq!(result.value, "ffmpeg");
        assert_eq!(
            result
                .skipped
                .iter()
                .map(CaptureBackendFailure::backend)
                .collect::<Vec<_>>(),
            vec![CaptureBackendPolicy::Libav]
        );
        assert_eq!(
            started.into_inner(),
            vec![CaptureBackendPolicy::Libav, CaptureBackendPolicy::Ffmpeg]
        );
    }

    #[test]
    fn named_backend_is_fail_fast_and_auto_aggregates_all_attempt_failures() {
        let named_starts = RefCell::new(Vec::new());
        let named_error = execute_backend_candidates(
            CaptureBackendPolicy::Libav,
            &[CaptureBackendPolicy::Libav, CaptureBackendPolicy::Ffmpeg],
            |backend| {
                named_starts.borrow_mut().push(backend);
                Err::<(), _>(
                    CaptureBackendFailure::attempt(
                        backend,
                        "decode",
                        anyhow::anyhow!("damaged packet"),
                    )
                    .into(),
                )
            },
        )
        .unwrap_err();
        assert_eq!(named_starts.into_inner(), vec![CaptureBackendPolicy::Libav]);
        assert_eq!(
            named_error.to_string(),
            "libav attempt failed during decode: damaged packet"
        );

        let auto_error = execute_backend_candidates(
            CaptureBackendPolicy::Auto,
            &[CaptureBackendPolicy::Libav, CaptureBackendPolicy::Ffmpeg],
            |backend| {
                Err::<(), _>(
                    CaptureBackendFailure::attempt(
                        backend,
                        "completion",
                        anyhow::anyhow!("worker stopped"),
                    )
                    .into(),
                )
            },
        )
        .unwrap_err();
        assert_eq!(
            auto_error.to_string(),
            "all capture backends failed: libav attempt failed during completion: worker stopped; ffmpeg attempt failed during completion: worker stopped"
        );
    }

    #[test]
    fn named_policies_never_start_an_automatic_fallback_candidate() {
        for policy in [
            CaptureBackendPolicy::VideoToolbox,
            CaptureBackendPolicy::Libav,
            CaptureBackendPolicy::Ffmpeg,
        ] {
            let started = RefCell::new(Vec::new());
            let error = execute_backend_candidates(
                policy,
                &[policy, CaptureBackendPolicy::Ffmpeg],
                |backend| {
                    started.borrow_mut().push(backend);
                    Err::<(), _>(
                        CaptureBackendFailure::attempt(
                            backend,
                            "decode",
                            anyhow::anyhow!("forced backend failure"),
                        )
                        .into(),
                    )
                },
            )
            .unwrap_err();

            assert_eq!(started.into_inner(), [policy]);
            assert_eq!(
                error.to_string(),
                format!(
                    "{} attempt failed during decode: forced backend failure",
                    policy.name()
                )
            );
        }
    }

    #[test]
    fn fatal_attempt_error_stops_auto_without_starting_another_backend() {
        let started = RefCell::new(Vec::new());
        let error = execute_backend_candidates(
            CaptureBackendPolicy::Auto,
            &[CaptureBackendPolicy::Libav, CaptureBackendPolicy::Ffmpeg],
            |backend| {
                started.borrow_mut().push(backend);
                Err::<(), _>(CaptureAttemptError::fatal(anyhow::anyhow!(
                    "encoder write failed"
                )))
            },
        )
        .unwrap_err();

        assert_eq!(started.into_inner(), vec![CaptureBackendPolicy::Libav]);
        assert_eq!(error.to_string(), "encoder write failed");
    }

    #[test]
    fn all_backends_failed_error_keeps_unavailable_phase_and_reason() {
        let error = execute_backend_candidates(
            CaptureBackendPolicy::Auto,
            &[CaptureBackendPolicy::Libav, CaptureBackendPolicy::Ffmpeg],
            |backend| match backend {
                CaptureBackendPolicy::Libav => Err::<(), _>(
                    CaptureBackendFailure::unavailable(
                        backend,
                        "eligibility",
                        anyhow::anyhow!("unsupported codec vp9"),
                    )
                    .into(),
                ),
                CaptureBackendPolicy::Ffmpeg => Err::<(), _>(
                    CaptureBackendFailure::attempt(
                        backend,
                        "decode",
                        anyhow::anyhow!("executable exited"),
                    )
                    .into(),
                ),
                CaptureBackendPolicy::Auto | CaptureBackendPolicy::VideoToolbox => unreachable!(),
            },
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "all capture backends failed: ffmpeg attempt failed during decode: executable exited; libav unavailable during eligibility: unsupported codec vp9"
        );
    }

    #[test]
    fn auto_drops_each_failed_attempt_before_restarting_from_frame_zero() {
        for phase in ["before first frame", "after first grid", "final frame"] {
            let resource_is_live = Cell::new(false);
            let starts = RefCell::new(Vec::new());
            let result = execute_backend_candidates(
                CaptureBackendPolicy::Auto,
                &[CaptureBackendPolicy::Libav, CaptureBackendPolicy::Ffmpeg],
                |backend| {
                    assert!(
                        !resource_is_live.replace(true),
                        "the previous {phase} attempt was not cleaned before {backend:?} started"
                    );
                    struct AttemptResource<'a>(&'a Cell<bool>);
                    impl Drop for AttemptResource<'_> {
                        fn drop(&mut self) {
                            self.0.set(false);
                        }
                    }
                    let _resource = AttemptResource(&resource_is_live);
                    starts.borrow_mut().push((backend, 0usize));
                    if backend == CaptureBackendPolicy::Libav {
                        Err(CaptureBackendFailure::attempt(
                            backend,
                            "decode",
                            anyhow::anyhow!("injected {phase} failure"),
                        )
                        .into())
                    } else {
                        Ok("ffmpeg")
                    }
                },
            )
            .unwrap();

            assert_eq!(result.value, "ffmpeg");
            assert!(!resource_is_live.get());
            assert_eq!(
                starts.into_inner(),
                vec![
                    (CaptureBackendPolicy::Libav, 0),
                    (CaptureBackendPolicy::Ffmpeg, 0),
                ]
            );
        }
    }

    #[cfg(not(feature = "in-process-decode"))]
    #[test]
    fn explicit_libav_policy_fails_fast_without_the_optional_build_feature() {
        let capture =
            Capture::plan(&preview_extract("preview.mkv"), Some(160), None, false).unwrap();

        let error = capture
            .start(
                CaptureBackendPolicy::Libav,
                FfmpegWindows::Separate,
                false,
                || Ok(()),
            )
            .err()
            .expect("feature-off libav policy must be unavailable");

        assert_eq!(
            error.to_string(),
            "libav unavailable during eligibility: rebuild with --features in-process-decode"
        );
    }

    #[cfg(not(all(target_os = "macos", feature = "in-process-decode")))]
    #[test]
    fn explicit_videotoolbox_policy_fails_fast_without_macos_feature_support() {
        let capture =
            Capture::plan(&preview_extract("preview.mkv"), Some(160), None, false).unwrap();

        let error = capture
            .start(
                CaptureBackendPolicy::VideoToolbox,
                FfmpegWindows::Separate,
                false,
                || Ok(()),
            )
            .err()
            .expect("unsupported VideoToolbox policy must be unavailable");

        assert_eq!(
            error.to_string(),
            "videotoolbox unavailable during eligibility: requires macOS and --features in-process-decode"
        );
    }

    #[cfg(feature = "in-process-decode")]
    #[test]
    fn libav_policy_skips_unsupported_codecs_before_starting_an_attempt() {
        let mut extract = preview_extract("preview.mkv");
        extract.media.as_mut().unwrap().codec = Some("vp9".to_owned());
        let capture = Capture::plan(&extract, Some(160), None, false).unwrap();

        let error = capture
            .start(
                CaptureBackendPolicy::Libav,
                FfmpegWindows::Separate,
                false,
                || Ok(()),
            )
            .err()
            .expect("unsupported codec must be unavailable before libav starts");

        assert_eq!(
            error.to_string(),
            "libav unavailable during eligibility: Capture backend libav is unavailable: only H.264 and HEVC are supported (found vp9)"
        );
    }

    #[cfg(all(target_os = "macos", feature = "in-process-decode"))]
    #[test]
    fn videotoolbox_policy_skips_unsupported_codecs_before_creating_a_device() {
        let mut extract = preview_extract("preview.mkv");
        extract.media.as_mut().unwrap().codec = Some("vp9".to_owned());
        let capture = Capture::plan(&extract, Some(160), None, false).unwrap();

        let error = capture
            .start(
                CaptureBackendPolicy::VideoToolbox,
                FfmpegWindows::Separate,
                false,
                || Ok(()),
            )
            .err()
            .expect("unsupported codec must be unavailable before VideoToolbox starts");

        assert_eq!(
            error.to_string(),
            "videotoolbox unavailable during eligibility: Capture backend videotoolbox is unavailable: only H.264 and HEVC are supported (found vp9)"
        );
    }

    #[cfg(all(target_os = "macos", feature = "in-process-decode"))]
    #[test]
    fn macos_auto_prefers_videotoolbox_before_software_and_ffmpeg() {
        let capture =
            Capture::plan(&preview_extract("preview.mkv"), Some(160), None, false).unwrap();

        assert_eq!(
            capture.candidates(CaptureBackendPolicy::Auto),
            [
                CaptureBackendPolicy::VideoToolbox,
                CaptureBackendPolicy::Libav,
                CaptureBackendPolicy::Ffmpeg,
            ]
        );
        assert_eq!(
            capture.candidates(CaptureBackendPolicy::VideoToolbox),
            [CaptureBackendPolicy::VideoToolbox]
        );
        assert_eq!(
            capture.candidates(CaptureBackendPolicy::Libav),
            [CaptureBackendPolicy::Libav]
        );
    }

    #[cfg(all(target_os = "macos", feature = "in-process-decode"))]
    #[test]
    fn macos_auto_retries_videotoolbox_then_libav_before_ffmpeg() {
        let capture =
            Capture::plan(&preview_extract("preview.mkv"), Some(160), None, false).unwrap();
        let started = RefCell::new(Vec::new());

        let result = execute_backend_candidates(
            CaptureBackendPolicy::Auto,
            capture.candidates(CaptureBackendPolicy::Auto),
            |backend| {
                started.borrow_mut().push(backend);
                match backend {
                    CaptureBackendPolicy::VideoToolbox => Err(CaptureBackendFailure::attempt(
                        backend,
                        "transfer",
                        anyhow::anyhow!("hardware surface was lost"),
                    )
                    .into()),
                    CaptureBackendPolicy::Libav => Err(CaptureBackendFailure::attempt(
                        backend,
                        "decode",
                        anyhow::anyhow!("damaged packet"),
                    )
                    .into()),
                    CaptureBackendPolicy::Ffmpeg => Ok("ffmpeg"),
                    CaptureBackendPolicy::Auto => unreachable!(),
                }
            },
        )
        .unwrap();

        assert_eq!(result.value, "ffmpeg");
        assert_eq!(
            started.into_inner(),
            [
                CaptureBackendPolicy::VideoToolbox,
                CaptureBackendPolicy::Libav,
                CaptureBackendPolicy::Ffmpeg,
            ]
        );
        assert_eq!(
            result
                .failures
                .iter()
                .map(CaptureBackendFailure::backend)
                .collect::<Vec<_>>(),
            [
                CaptureBackendPolicy::VideoToolbox,
                CaptureBackendPolicy::Libav
            ]
        );
    }

    #[cfg(all(target_os = "macos", feature = "in-process-decode"))]
    #[test]
    fn macos_auto_skips_media_capability_failures_without_disabling_later_attempts() {
        let capture =
            Capture::plan(&preview_extract("preview.mkv"), Some(160), None, false).unwrap();
        let started = RefCell::new(Vec::new());

        for media_index in 0..2 {
            let result = execute_backend_candidates(
                CaptureBackendPolicy::Auto,
                capture.candidates(CaptureBackendPolicy::Auto),
                |backend| {
                    started.borrow_mut().push((media_index, backend));
                    match backend {
                        CaptureBackendPolicy::VideoToolbox => {
                            Err(CaptureBackendFailure::unavailable(
                                backend,
                                "eligibility",
                                anyhow::anyhow!("unsupported media capability"),
                            )
                            .into())
                        }
                        CaptureBackendPolicy::Libav => Ok("libav"),
                        CaptureBackendPolicy::Auto | CaptureBackendPolicy::Ffmpeg => unreachable!(),
                    }
                },
            )
            .unwrap();

            assert_eq!(result.value, "libav");
            assert_eq!(
                result.skipped[0].to_string(),
                "videotoolbox unavailable during eligibility: unsupported media capability"
            );
        }

        assert_eq!(
            started.into_inner(),
            [
                (0, CaptureBackendPolicy::VideoToolbox),
                (0, CaptureBackendPolicy::Libav),
                (1, CaptureBackendPolicy::VideoToolbox),
                (1, CaptureBackendPolicy::Libav),
            ]
        );
    }

    #[cfg(all(target_os = "macos", feature = "in-process-decode"))]
    #[test]
    fn macos_auto_retries_videotoolbox_for_later_media_after_runtime_failure() {
        let capture =
            Capture::plan(&preview_extract("preview.mkv"), Some(160), None, false).unwrap();
        let started = RefCell::new(Vec::new());

        for media_index in 0..2 {
            let result = execute_backend_candidates(
                CaptureBackendPolicy::Auto,
                capture.candidates(CaptureBackendPolicy::Auto),
                |backend| {
                    started.borrow_mut().push((media_index, backend));
                    match backend {
                        CaptureBackendPolicy::VideoToolbox => Err(CaptureBackendFailure::attempt(
                            backend,
                            "decode",
                            anyhow::anyhow!("frame timestamp regressed"),
                        )
                        .into()),
                        CaptureBackendPolicy::Libav => Ok("libav"),
                        CaptureBackendPolicy::Auto | CaptureBackendPolicy::Ffmpeg => unreachable!(),
                    }
                },
            )
            .unwrap();

            assert_eq!(result.value, "libav");
            assert_eq!(
                result.failures[0].backend(),
                CaptureBackendPolicy::VideoToolbox
            );
        }

        assert_eq!(
            started.into_inner(),
            [
                (0, CaptureBackendPolicy::VideoToolbox),
                (0, CaptureBackendPolicy::Libav),
                (1, CaptureBackendPolicy::VideoToolbox),
                (1, CaptureBackendPolicy::Libav),
            ]
        );
    }

    #[cfg(all(target_os = "macos", feature = "in-process-decode"))]
    #[test]
    fn macos_auto_releases_each_failed_attempt_before_starting_the_next_backend() {
        let capture =
            Capture::plan(&preview_extract("preview.mkv"), Some(160), None, false).unwrap();
        let resource_is_live = Cell::new(false);
        let started = RefCell::new(Vec::new());

        let result = execute_backend_candidates(
            CaptureBackendPolicy::Auto,
            capture.candidates(CaptureBackendPolicy::Auto),
            |backend| {
                assert!(
                    !resource_is_live.replace(true),
                    "the previous attempt was not released before {backend:?} started"
                );
                struct AttemptResource<'a>(&'a Cell<bool>);
                impl Drop for AttemptResource<'_> {
                    fn drop(&mut self) {
                        self.0.set(false);
                    }
                }
                let _resource = AttemptResource(&resource_is_live);
                started.borrow_mut().push(backend);
                match backend {
                    CaptureBackendPolicy::VideoToolbox | CaptureBackendPolicy::Libav => {
                        Err(CaptureBackendFailure::attempt(
                            backend,
                            "completion",
                            anyhow::anyhow!("injected cleanup failure"),
                        )
                        .into())
                    }
                    CaptureBackendPolicy::Ffmpeg => Ok("ffmpeg"),
                    CaptureBackendPolicy::Auto => unreachable!(),
                }
            },
        )
        .unwrap();

        assert_eq!(result.value, "ffmpeg");
        assert!(!resource_is_live.get());
        assert_eq!(
            started.into_inner(),
            [
                CaptureBackendPolicy::VideoToolbox,
                CaptureBackendPolicy::Libav,
                CaptureBackendPolicy::Ffmpeg,
            ]
        );
    }

    #[cfg(feature = "in-process-decode")]
    #[test]
    fn auto_skips_unsupported_codecs_before_its_in_process_attempts() {
        let mut extract = preview_extract("preview.mkv");
        extract.media.as_mut().unwrap().codec = Some("vp9".to_owned());
        let capture = Capture::plan(&extract, Some(160), None, false).unwrap();
        let started = RefCell::new(Vec::new());
        let expected = capture.candidates(CaptureBackendPolicy::Auto).to_vec();

        let result = execute_backend_candidates(
            CaptureBackendPolicy::Auto,
            capture.candidates(CaptureBackendPolicy::Auto),
            |backend| {
                started.borrow_mut().push(backend);
                if backend != CaptureBackendPolicy::Ffmpeg {
                    return capture
                        .start(backend, FfmpegWindows::Separate, false, || Ok(()))
                        .map(|_| unreachable!())
                        .map_err(Into::into);
                }
                Ok("ffmpeg")
            },
        )
        .unwrap();

        assert_eq!(result.value, "ffmpeg");
        assert_eq!(started.into_inner(), expected);
        assert!(result.skipped.iter().all(|failure| {
            matches!(
                failure.backend(),
                CaptureBackendPolicy::VideoToolbox | CaptureBackendPolicy::Libav
            ) && failure
                .to_string()
                .contains("only H.264 and HEVC are supported (found vp9)")
        }));
    }

    #[test]
    #[ignore = "requires ffmpeg and ffprobe with mux statistics"]
    fn shared_ffmpeg_matches_separate_windows_for_every_tile_and_source_pts() {
        let mut extract = preview_extract("tests/fixtures/preview-drain.mkv");
        extract.media = None;
        let capture = Capture::plan(&extract, Some(160), None, true).unwrap();
        let plan = capture.capture_plan();
        assert!(plan.can_share_decode(false));
        let collect = |mode| {
            let stream = capture
                .start(CaptureBackendPolicy::Ffmpeg, mode, true, || Ok(()))
                .unwrap();
            let mut tiles = std::collections::BTreeMap::new();
            for _ in 0..plan.capture_frames() * plan.windows().len() {
                let tile = stream.recv().unwrap();
                assert!(
                    tiles
                        .insert((tile.animation_index, tile.capture_index), tile.image)
                        .is_none()
                );
            }
            (tiles, stream.finish().unwrap().authority)
        };
        let (reference, sources) = collect(FfmpegWindows::Separate);
        let (shared, actual) = collect(FfmpegWindows::Shared);
        for &window in plan.slot_windows() {
            for i in 0..plan.capture_frames() {
                assert_eq!(
                    actual[window].frames[i].source_pts,
                    sources[window].frames[i].source_pts
                );
                assert_eq!(
                    actual[window].frames[i].source_time_base,
                    sources[window].frames[i].source_time_base
                );
                assert!(
                    shared[&(i, window)] == reference[&(i, window)],
                    "frame {i}, window {window}"
                );
            }
        }
    }

    #[test]
    #[ignore = "requires FFmpeg and the representative Preview input"]
    fn ffmpeg_eof_padding_shares_the_last_complete_tile() {
        let mut extract = preview_extract("sample/input.mkv");
        extract.number = 1;
        extract.vfilter = Some("trim=end_frame=1".to_owned());
        let capture = Capture::plan(&extract, Some(160), None, false).unwrap();
        let stream = capture
            .start(
                CaptureBackendPolicy::Ffmpeg,
                FfmpegWindows::Separate,
                false,
                || Ok(()),
            )
            .unwrap();
        let first = stream.recv().unwrap();
        for index in 1..stream.plan().capture_frames() {
            let frame = stream.recv().unwrap();
            assert_eq!(frame.animation_index, index);
            assert!(Arc::ptr_eq(&first.image, &frame.image));
        }
        stream.finish().unwrap();
    }

    #[test]
    #[ignore = "requires FFmpeg and the representative Preview input"]
    fn ffmpeg_capture_stream_emits_complete_preview_frames_and_authority() {
        let capture =
            Capture::plan(&preview_extract("sample/input.mkv"), Some(160), None, false).unwrap();
        let stream = capture
            .start(
                CaptureBackendPolicy::Ffmpeg,
                FfmpegWindows::Separate,
                true,
                || Ok(()),
            )
            .unwrap();
        let plan = stream.plan();
        let capture_count = plan.capture_count();
        let capture_frames = plan.capture_frames();
        let frame_dimensions = plan.frame_dimensions();

        for _ in 0..capture_count * capture_frames {
            let frame = stream.recv().unwrap();
            assert!(frame.capture_index < capture_count);
            assert!(frame.animation_index < capture_frames);
            assert_eq!(frame.image.dimensions(), frame_dimensions);
        }

        let completion = stream.finish().unwrap();
        assert_eq!(completion.authority.len(), capture_count);
        assert_eq!(completion.diagnostics.backend, "ffmpeg");
        assert!(
            completion
                .authority
                .iter()
                .all(|capture| capture.frames.len() == capture_frames)
        );
    }
}

#[cfg(test)]
mod probe_tests {
    use super::*;
    #[cfg(feature = "in-process-decode")]
    use std::path::PathBuf;

    #[cfg(feature = "in-process-decode")]
    fn preview_avif() -> PathBuf {
        // Reuse the in-process encoder to build a tiny real AVIF (1.5s, 64x64,
        // 20fps, 30 frames) that the probe can read, with no external fixtures.
        let path =
            std::env::temp_dir().join(format!("gridthumb-probe-test-{}.avif", std::process::id()));
        let mut encoder = crate::command::InProcessAvifEncoder::start(&path, 64, 64, 20.0, 30, 8)
            .expect("starting the in-process encoder");
        for frame in 0..30 {
            let grid = image::RgbImage::from_fn(64, 64, |x, y| {
                let v = ((x + y + frame * 3) % 256) as u8;
                image::Rgb([v, v.wrapping_mul(2), v.wrapping_mul(3)])
            });
            encoder.write_grid(grid).unwrap();
        }
        encoder.finish().unwrap();
        path
    }

    #[test]
    fn probe_fields_complete_requires_every_field() {
        let none = ProbeFields {
            timing: MediaTiming::default(),
            duration_s: None,
            width: None,
            height: None,
            codec: None,
            source_time_base: None,
        };
        assert!(!none.complete());
        assert!(
            ProbeFields {
                timing: MediaTiming::default(),
                duration_s: Some(1.5),
                width: Some(64),
                height: Some(64),
                codec: Some("av1".to_owned()),
                source_time_base: Some(Rational::new(1, 1_024)),
            }
            .complete()
        );
    }

    #[cfg(feature = "in-process-decode")]
    #[test]
    fn in_process_probe_reads_preview_timeline_fields() {
        let path = preview_avif();
        let fields = in_process_probe(&path).expect("probing the encoded AVIF");
        assert_eq!(fields.duration_s, Some(1.5));
        assert_eq!(fields.width, Some(64));
        assert_eq!(fields.height, Some(64));
        assert_eq!(fields.codec.as_deref(), Some("av1"));
        // The AVIF demuxer exposes stream time base 1/1; the probe mirrors
        // exactly what ffprobe would report for the same file.
        assert_eq!(fields.source_time_base, Some(Rational::new(1, 1)));
        let _ = std::fs::remove_file(&path);
    }
}
