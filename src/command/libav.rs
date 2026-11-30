//! Optional software libav Capture backend for the fixed Preview profile.

use crate::command::frame_schedule::SourceFrame;
use crate::command::{
    CaptureAttempt, CaptureAuthority, CaptureCompletion, CaptureDiagnostics, CaptureFrame,
    CaptureMetrics, CapturePlan, SourceSelection,
};
use anyhow::{Context, ensure};
use ffmpeg::codec::{discard::Discard, threading};
use ffmpeg::filter;
use ffmpeg::media::Type as MediaType;
use ffmpeg::util::frame::video::Video;
use ffmpeg_next as ffmpeg;
use image::RgbImage;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
    time::Instant,
};

const NONREF_RECOVERY_MARGIN_S: f64 = 0.125;

// ---------------------------------------------------------------------------
// Temporary prototype layer (hwaccel-dt branch): native parser + shared
// hardware device (D3D11VA / D3D12VA / CUDA) with counting probes, thread
// control and RGB/PTS dumps. Inert unless VIMG_PROTO_* env vars are set.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum ProtoHw {
    D3d11Va,
    D3d12Va,
    Cuda,
}

impl ProtoHw {
    const fn device_type(self) -> ffmpeg::ffi::AVHWDeviceType {
        match self {
            ProtoHw::D3d11Va => ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
            ProtoHw::D3d12Va => ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D12VA,
            ProtoHw::Cuda => ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
        }
    }

    const fn pixel_format(self) -> i32 {
        match self {
            ProtoHw::D3d11Va => ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_D3D11 as i32,
            ProtoHw::D3d12Va => ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_D3D12 as i32,
            ProtoHw::Cuda => ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_CUDA as i32,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            ProtoHw::D3d11Va => "d3d11va",
            ProtoHw::D3d12Va => "d3d12va",
            ProtoHw::Cuda => "cuda",
        }
    }
}

#[derive(Clone, Debug)]
struct ProtoConfig {
    hwaccel: Option<ProtoHw>,
    probe: bool,
    dump_dir: Option<PathBuf>,
    dump_slots: std::ops::Range<usize>,
}

impl Default for ProtoConfig {
    fn default() -> Self {
        Self {
            hwaccel: None,
            probe: false,
            dump_dir: None,
            dump_slots: 0..0,
        }
    }
}

fn proto_config() -> ProtoConfig {
    let mut config = ProtoConfig::default();
    if let Ok(value) = std::env::var("VIMG_PROTO_HWACCEL") {
        config.hwaccel = Some(match value.to_ascii_lowercase().as_str() {
            "d3d11va" => ProtoHw::D3d11Va,
            "d3d12va" => ProtoHw::D3d12Va,
            "cuda" => ProtoHw::Cuda,
            other => panic!("VIMG_PROTO_HWACCEL must be d3d11va, d3d12va or cuda, got {other}"),
        });
    }
    config.probe = std::env::var("VIMG_PROTO_PROBE").is_ok_and(|value| value == "1");
    config.dump_dir = std::env::var_os("VIMG_PROTO_DUMP_DIR").map(PathBuf::from);
    if config.dump_dir.is_some() {
        config.probe = true;
    }
    config
}

/// Shared hardware device context; each worker takes its own `av_buffer_ref`.
struct ProtoHwDevice(*mut ffmpeg::ffi::AVBufferRef);

unsafe impl Send for ProtoHwDevice {}
unsafe impl Sync for ProtoHwDevice {}

impl Drop for ProtoHwDevice {
    fn drop(&mut self) {
        unsafe { ffmpeg::ffi::av_buffer_unref(&mut self.0) };
    }
}

fn create_hw_device(backend: ProtoHw) -> anyhow::Result<Arc<ProtoHwDevice>> {
    let mut device: *mut ffmpeg::ffi::AVBufferRef = std::ptr::null_mut();
    let name = match backend {
        ProtoHw::Cuda => c"0".as_ptr(),
        ProtoHw::D3d11Va | ProtoHw::D3d12Va => std::ptr::null(),
    };
    let result = unsafe {
        ffmpeg::ffi::av_hwdevice_ctx_create(
            &mut device,
            backend.device_type(),
            name,
            std::ptr::null_mut(),
            0,
        )
    };
    if result < 0 || device.is_null() {
        anyhow::bail!(
            "proto hwaccel {} device creation failed: {}",
            backend.label(),
            ffmpeg::Error::from(result)
        );
    }
    Ok(Arc::new(ProtoHwDevice(device)))
}

thread_local! {
    static PROTO_HW_FORMAT: std::cell::Cell<i32> = const { std::cell::Cell::new(-1) };
}

/// Decoder `get_format` callback: demand the configured hardware pixel format.
/// Returning `AV_PIX_FMT_NONE` (instead of falling back to software) makes the
/// decoder open fail loudly when the hardware path is unavailable.
unsafe extern "C" fn proto_get_format(
    _context: *mut ffmpeg::ffi::AVCodecContext,
    pix_fmts: *const ffmpeg::ffi::AVPixelFormat,
) -> ffmpeg::ffi::AVPixelFormat {
    unsafe {
        let wanted = PROTO_HW_FORMAT.with(std::cell::Cell::get);
        if wanted >= 0 && !pix_fmts.is_null() {
            let mut cursor = pix_fmts;
            while *cursor != ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE {
                if *cursor as i32 == wanted {
                    return *cursor;
                }
                cursor = cursor.add(1);
            }
        }
        ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE
    }
}

#[derive(Default)]
struct ProtoCounters {
    packets: usize,
    hw_decoded: usize,
    transfers: usize,
    send_s: f64,
    receive_s: f64,
    emit_s: f64,
}

fn pix_fmt_name(format: ffmpeg::ffi::AVPixelFormat) -> String {
    unsafe {
        let descriptor = ffmpeg::ffi::av_pix_fmt_desc_get(format);
        if descriptor.is_null() {
            return format!("pixfmt:{}", format as i32);
        }
        let name = (*descriptor).name;
        if name.is_null() {
            return format!("pixfmt:{}", format as i32);
        }
        std::ffi::CStr::from_ptr(name)
            .to_string_lossy()
            .into_owned()
    }
}

fn device_type_name(kind: ffmpeg::ffi::AVHWDeviceType) -> String {
    unsafe {
        let name = ffmpeg::ffi::av_hwdevice_get_type_name(kind);
        if name.is_null() {
            "unknown".to_owned()
        } else {
            std::ffi::CStr::from_ptr(name)
                .to_string_lossy()
                .into_owned()
        }
    }
}

/// Pixel format of the software frames produced by `av_hwframe_transfer_data`
/// for this decoder (its hw frames context sw_format).
fn proto_sw_format(decoder: &ffmpeg::decoder::Video) -> Option<String> {
    unsafe {
        let frames = (*decoder.as_ptr()).hw_frames_ctx;
        if frames.is_null() {
            return None;
        }
        let hw_frames = (*frames).data as *mut ffmpeg::ffi::AVHWFramesContext;
        if hw_frames.is_null() {
            return None;
        }
        Some(pix_fmt_name((*hw_frames).sw_format))
    }
}

/// Software frame matching a hardware frame's hw frames context
/// (sw_format/size), pre-allocated for `av_hwframe_transfer_data`. D3D11VA
/// pools are 16-line aligned (1088 for 1080p): allocate at the coded size so
/// the transfer crops the padding rows.
fn hw_sw_frame(hw_frame: &Video) -> Option<Video> {
    unsafe {
        let frames = (*hw_frame.as_ptr()).hw_frames_ctx;
        if frames.is_null() {
            return None;
        }
        let hw_frames = (*frames).data as *mut ffmpeg::ffi::AVHWFramesContext;
        if hw_frames.is_null() {
            return None;
        }
        let format = ffmpeg::format::Pixel::from((*hw_frames).sw_format);
        Some(Video::new(format, hw_frame.width(), hw_frame.height()))
    }
}

const DECODER_THREADS: usize = 2;
/// Allow four frame threads for long seek prerolls. Shorter windows keep
/// two threads to reduce decoder buffers and competition with slow workers.
/// This only selects decoder parallelism; the seek and frame-selection rules
/// are unchanged. The threshold is measured with the fixed Preview profile;
/// see report.md for CLI/service timings and the remaining memory limits.
const LONG_PREROLL_THRESHOLD_S: f64 = 6.0;
const DECODER_THREADS_LONG_PREROLL: usize = 4;
type AuthorityRecords = Arc<Mutex<Vec<Option<Vec<SourceSelection>>>>>;

pub(super) fn start(
    plan: &CapturePlan,
    authority: bool,
    wait_for_cleanup: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<Box<dyn CaptureAttempt>> {
    ffmpeg::init().context("initializing software libav")?;
    let proto = proto_config();
    let hw_device = match proto.hwaccel {
        Some(backend) => Some(create_hw_device(backend)?),
        None => None,
    };

    // NOTE: Capture-point concurrency limiting for in-process backends requires
    // per-frame semaphore gating inside `emit_scheduled_frames`. The plan-level
    // `concurrency` value is stored but not yet enforced here; all capture
    // workers run concurrently.
    let _ = plan.concurrency();

    let window_count = plan.windows().len();
    let records = authority.then(|| Arc::new(Mutex::new(vec![None; window_count])));
    let ready = Arc::new(FrameReady::default());
    // Own each decoder as it starts so an interrupted first window is also
    // disconnected and joined on the early return below.
    let mut attempt = LibavCaptureAttempt {
        workers: Vec::with_capacity(window_count),
        records,
        ready: Arc::clone(&ready),
    };
    let windows = plan
        .windows()
        .iter()
        .copied()
        .zip(plan.schedules().iter().cloned());
    start_windows(windows, wait_for_cleanup, |(window, schedule)| {
        let (sender, receiver) = sync_channel(2);
        let sender = FrameSender {
            sender: Some(sender),
            ready: Arc::clone(&ready),
        };
        ready.frames.lock().unwrap().receivers.push(receiver);
        let video = plan.video().to_owned();
        let dimensions = plan.frame_dimensions();
        let records = attempt.records.clone();
        let mut proto_for_worker = proto.clone();
        if proto.dump_dir.is_some() {
            proto_for_worker.dump_slots = plan.slots_for_window(window.capture_index());
        }
        let hw_device_for_worker = hw_device.clone();
        #[cfg(all(test, windows))]
        let observer = super::native_drain::testing::WINDOW.with_borrow(Clone::clone);
        attempt.workers.push(thread::spawn(move || {
            let result = decode_capture(DecodeRequest {
                video: &video,
                capture_index: window.capture_index(),
                start_s: window.start_s(),
                dimensions,
                schedule,
                sender: &sender,
                records,
                cancelled: &sender.ready.cancelled,
                proto: proto_for_worker,
                hw_device: hw_device_for_worker,
                #[cfg(all(test, windows))]
                observer: observer.as_ref(),
            });
            if let Err(error) = &result {
                let _ = sender.send(Err(anyhow::anyhow!("libav capture failed: {error:#}")));
            }
            #[cfg(all(test, windows))]
            if let Some(observer) = observer {
                observer(super::native_drain::testing::Window::Exited(
                    window.capture_index(),
                ));
            }
            result
        }));
    })?;
    Ok(Box::new(attempt))
}

// Delay fan-out and encoder allocation, including for a single-window clip.
fn start_windows<W>(
    mut windows: impl Iterator<Item = W>,
    after_first: impl FnOnce() -> anyhow::Result<()>,
    mut start: impl FnMut(W),
) -> anyhow::Result<()> {
    if let Some(first) = windows.next() {
        start(first);
        after_first()?;
        windows.for_each(start);
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn cleanup_gate_releases_only_the_first_physical_window_until_it_opens() {
    use std::cell::RefCell;
    for window_count in [1, 3, 9] {
        for cancelled in [false, true] {
            let started = RefCell::new(Vec::new());
            let result = start_windows(
                0..window_count,
                || {
                    assert_eq!(*started.borrow(), [0]);
                    anyhow::ensure!(!cancelled, "preview cancelled");
                    Ok(())
                },
                |index| started.borrow_mut().push(index),
            );
            assert_eq!(result.is_err(), cancelled);
            let expected = if cancelled { 1 } else { window_count };
            assert_eq!(started.into_inner(), (0..expected).collect::<Vec<_>>());
        }
    }
}

pub(super) fn availability(plan: &CapturePlan) -> anyhow::Result<()> {
    plan.ensure_in_process_preview_profile(crate::command::CaptureBackendPolicy::Libav)
}

struct LibavCaptureAttempt {
    workers: Vec<JoinHandle<anyhow::Result<CaptureMetrics>>>,
    records: Option<AuthorityRecords>,
    ready: Arc<FrameReady>,
}

#[derive(Default)]
struct ReadyFrames {
    receivers: Vec<Receiver<anyhow::Result<CaptureFrame>>>,
    next: usize,
}

#[derive(Default)]
struct FrameReady {
    // Packet readers share this flag without contending on the readiness lock.
    cancelled: Box<AtomicBool>,
    frames: Mutex<ReadyFrames>,
    changed: Condvar,
}

impl FrameReady {
    fn notify(&self) {
        // Serialize notification with scan -> wait. Enqueueing never holds
        // this lock: a full bounded channel must not block the consumer.
        let _guard = self.frames.lock().unwrap();
        self.changed.notify_one();
    }
}

impl super::CaptureInterrupt for FrameReady {
    fn interrupt(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.frames.lock().unwrap().receivers.clear();
        self.changed.notify_all();
    }
}

struct FrameSender {
    sender: Option<SyncSender<anyhow::Result<CaptureFrame>>>,
    ready: Arc<FrameReady>,
}

impl FrameSender {
    fn send(
        &self,
        frame: anyhow::Result<CaptureFrame>,
    ) -> Result<(), std::sync::mpsc::SendError<anyhow::Result<CaptureFrame>>> {
        let result = self.sender.as_ref().unwrap().send(frame);
        self.ready.notify();
        result
    }
}

impl Drop for FrameSender {
    fn drop(&mut self) {
        // Disconnect first, then wake the reader, including on worker panic.
        // Otherwise it could observe an empty connected channel and sleep forever.
        self.sender.take();
        self.ready.notify();
    }
}

impl CaptureAttempt for LibavCaptureAttempt {
    fn interrupt_handle(&self) -> Option<Arc<dyn super::CaptureInterrupt>> {
        Some(self.ready.clone())
    }

    fn recv(&self) -> anyhow::Result<CaptureFrame> {
        let mut frames = self.ready.frames.lock().unwrap();
        loop {
            let count = frames.receivers.len();
            let mut any_connected = false;
            for offset in 0..count {
                let index = (frames.next + offset) % count;
                match frames.receivers[index].try_recv() {
                    Ok(frame) => {
                        frames.next += 1;
                        return frame;
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => any_connected = true,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
                }
            }
            if !any_connected {
                ensure!(
                    !self.ready.cancelled.load(Ordering::Acquire),
                    "libav capture cancelled"
                );
                anyhow::bail!("libav capture stream ended before all frames were produced");
            }
            // The queue scan, cancellation and transition to waiting share a
            // lock, so neither a first frame nor an interrupt can be missed.
            frames = self.ready.changed.wait(frames).unwrap();
        }
    }

    fn finish(mut self: Box<Self>) -> anyhow::Result<CaptureCompletion> {
        self.ready.frames.lock().unwrap().receivers.clear();
        let workers = std::mem::take(&mut self.workers);
        let records = self.records.take();
        let mut worker_error = None;
        let mut metrics = CaptureMetrics::default();
        for worker in workers {
            let result = worker
                .join()
                .map_err(|_| anyhow::anyhow!("libav decoder worker panicked"))
                .and_then(|result| result);
            match result {
                Ok(worker_metrics) => metrics.include_worker(worker_metrics),
                Err(error) if worker_error.is_none() => worker_error = Some(error),
                Err(_) => {}
            }
        }
        if let Some(error) = worker_error {
            return Err(error);
        }
        let authority = records
            .map(|records| {
                Arc::try_unwrap(records)
                    .map_err(|_| {
                        anyhow::anyhow!(
                            "libav decoder records remained shared after worker completion"
                        )
                    })?
                    .into_inner()
                    .unwrap()
                    .into_iter()
                    .enumerate()
                    .map(|(capture_index, frames)| {
                        Ok(CaptureAuthority {
                            capture_index,
                            frames: frames
                                .context("libav decoder produced no source PTS record")?,
                        })
                    })
                    .collect::<anyhow::Result<Vec<_>>>()
            })
            .transpose()?
            .unwrap_or_default();
        Ok(CaptureCompletion {
            authority,
            diagnostics: CaptureDiagnostics {
                backend: "libav",
                availability: std::time::Duration::ZERO,
                setup: std::time::Duration::ZERO,
                metrics,
            },
        })
    }
}

impl Drop for LibavCaptureAttempt {
    fn drop(&mut self) {
        super::CaptureInterrupt::interrupt(self.ready.as_ref());
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

struct DecodeRequest<'a> {
    #[cfg(all(test, windows))]
    observer: Option<&'a super::native_drain::testing::Observer>,
    video: &'a std::path::Path,
    capture_index: usize,
    start_s: f32,
    dimensions: (u32, u32),
    schedule: crate::command::frame_schedule::FrameSchedule,
    sender: &'a FrameSender,
    records: Option<AuthorityRecords>,
    cancelled: &'a AtomicBool,
    proto: ProtoConfig,
    hw_device: Option<Arc<ProtoHwDevice>>,
}

fn decode_capture(request: DecodeRequest<'_>) -> anyhow::Result<CaptureMetrics> {
    let started = std::time::Instant::now();
    let DecodeRequest {
        #[cfg(all(test, windows))]
        observer,
        video,
        capture_index,
        start_s,
        dimensions,
        mut schedule,
        sender,
        records,
        cancelled,
        proto,
        hw_device,
    } = request;
    let mut counters = ProtoCounters::default();
    ensure!(
        !cancelled.load(Ordering::Acquire),
        "libav capture cancelled"
    );
    let open_started = Instant::now();
    let mut input = ffmpeg::format::input(video)
        .with_context(|| format!("opening input {}", video.display()))?;
    let open_s = open_started.elapsed().as_secs_f64();
    let stream = input
        .streams()
        .best(MediaType::Video)
        .context("libav capture is unavailable: input has no video stream")?;
    let codec_id = stream.parameters().id();
    ensure!(
        matches!(codec_id, ffmpeg::codec::Id::H264 | ffmpeg::codec::Id::HEVC),
        "libav capture is unavailable: only H.264 and HEVC are supported"
    );
    let stream_index = stream.index();
    let time_base = stream.time_base();
    let source_time_base = crate::command::frame_schedule::Rational::new(
        time_base.numerator(),
        time_base.denominator(),
    );
    ensure!(
        source_time_base == schedule.source_time_base(),
        "libav capture is unavailable: planned and decoded source time bases differ"
    );
    let parameters = stream.parameters();
    // Demux only the selected video stream: non-video packets (this input can
    // carry dozens of subtitle tracks) are dropped inside av_read_frame
    // instead of being allocated, delivered, and skipped per packet.
    for mut other in input.streams_mut() {
        if other.index() != stream_index {
            unsafe { (*other.as_mut_ptr()).discard = ffmpeg::ffi::AVDiscard::AVDISCARD_ALL };
        }
    }
    let target = (f64::from(start_s) * ffmpeg::ffi::AV_TIME_BASE as f64).round() as i64;
    let seek_started = Instant::now();
    ensure!(
        !cancelled.load(Ordering::Acquire),
        "libav capture cancelled"
    );
    input
        .seek(target, ..target)
        .context("libav capture seek failed")?;
    let seek_s = seek_started.elapsed().as_secs_f64();
    // Prototype bisection: demux-only mode (open + seek + drain ~250 video
    // packets, never create a decoder) to attribute the per-job leak.
    if std::env::var("VIMG_PROTO_NO_DECODE").is_ok_and(|value| value == "1") {
        let mut packets_seen = 0;
        for (packet_stream, _) in input.packets() {
            if packet_stream.index() == stream_index {
                packets_seen += 1;
                if packets_seen >= 250 {
                    break;
                }
            }
        }
        return Err(anyhow::anyhow!(
            "proto no-decode mode: demuxed {packets_seen} video packets, decoder skipped"
        ));
    }
    // The decoder opens lazily on the first video packet after the seek: its
    // pts exposes the preroll length, which selects the frame-thread count.
    // The scaler is created together with the decoder and always lives as
    // long as it does.
    let mut decode_pipeline: Option<(ffmpeg::decoder::Video, filter::Graph)> = None;

    let mut decoded = Video::empty();
    let mut rgb = Video::empty();
    let mut input_frame_index = 0_i64;
    let mut previous_rgb = None;
    let mut pending_decoded = None;
    let mut last_duration = None;
    let mut packet_durations = HashMap::new();
    let mut decoder_threads_used = 0;
    let mut selected = records.as_ref().map(|_| Vec::with_capacity(30));
    let mut metrics = CaptureMetrics::default();
    let mut setup_s = 0.0;
    for (packet_stream, packet) in input.packets() {
        ensure!(
            !cancelled.load(Ordering::Acquire),
            "libav capture cancelled"
        );
        if packet_stream.index() != stream_index {
            continue;
        }
        if let Some(pts) = packet.pts()
            && packet.duration() > 0
        {
            packet_durations.insert(pts, packet.duration());
        }
        if decode_pipeline.is_none() {
            // First video packet of the seek: its pts is the preroll start, so
            // the preroll length is known before any decoding happens.
            let preroll_s = packet
                .pts()
                .map(|pts| (f64::from(start_s) - pts as f64 * f64::from(time_base)).max(0.0))
                .unwrap_or(0.0);
            let threshold = LONG_PREROLL_THRESHOLD_S;
            // Ignored service benchmarks compare policies in one test binary.
            #[cfg(test)]
            let threshold = std::env::var("VIMG_BENCH_DT3_THRESHOLD")
                .ok()
                .and_then(|value| value.parse::<f64>().ok())
                .filter(|value| value.is_finite() && *value >= 0.0)
                .unwrap_or(threshold);
            let threads = if preroll_s > threshold {
                DECODER_THREADS_LONG_PREROLL
            } else {
                DECODER_THREADS
            };
            // Prototype knob: force decoder thread count (VIMG_PROTO_DT).
            let threads = std::env::var("VIMG_PROTO_DT")
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(threads);
            decoder_threads_used = threads;
            let setup_started = Instant::now();
            let mut opened =
                open_proto_decoder(&parameters, codec_id, threads, &proto, hw_device.as_ref())?;
            opened.skip_frame(Discard::NonReference);
            let graph_pix_fmt = if proto.hwaccel.is_some() {
                proto_sw_format(&opened).unwrap_or_else(|| "nv12".to_owned())
            } else {
                opened
                    .format()
                    .descriptor()
                    .context("libav capture is unavailable: decoder pixel format is unsupported")?
                    .name()
                    .to_owned()
            };
            let opened_scaler =
                production_scale_filter(&opened, dimensions, time_base, &graph_pix_fmt)?;
            setup_s = setup_started.elapsed().as_secs_f64();
            decode_pipeline = Some((opened, opened_scaler));
            #[cfg(all(test, windows))]
            if let Some(observer) = observer {
                observer(super::native_drain::testing::Window::Opened(capture_index));
            }
        }
        let (active_decoder, active_scaler) =
            decode_pipeline.as_mut().expect("decoder opened above");
        if let Some(pts) = packet.dts().or_else(|| packet.pts()) {
            let seconds = pts as f64 * f64::from(time_base);
            if seconds >= f64::from(start_s) - NONREF_RECOVERY_MARGIN_S {
                active_decoder.skip_frame(Discard::Default);
            }
        }
        if proto.probe {
            counters.packets += 1;
        }
        let send_started = Instant::now();
        active_decoder.send_packet(&packet)?;
        counters.send_s += send_started.elapsed().as_secs_f64();
        receive_frames(
            active_decoder,
            active_scaler,
            &mut decoded,
            &mut rgb,
            &mut schedule,
            source_time_base,
            sender,
            &mut input_frame_index,
            &mut previous_rgb,
            &mut pending_decoded,
            &mut last_duration,
            &packet_durations,
            &mut selected,
            &mut metrics,
            &proto,
            &mut counters,
        )?;
        if schedule.is_complete() {
            break;
        }
    }
    // The packet loop ended: if the schedule still isn't full, drain the
    // decoder (EOF) and emit any pending source frame. No video packets at
    // all is an error.
    let (mut active_decoder, mut active_scaler) =
        decode_pipeline.context("libav capture received no video packets")?;
    if !schedule.is_complete() {
        active_decoder.send_eof()?;
        receive_frames(
            &mut active_decoder,
            &mut active_scaler,
            &mut decoded,
            &mut rgb,
            &mut schedule,
            source_time_base,
            sender,
            &mut input_frame_index,
            &mut previous_rgb,
            &mut pending_decoded,
            &mut last_duration,
            &packet_durations,
            &mut selected,
            &mut metrics,
            &proto,
            &mut counters,
        )?;
    }
    if !schedule.is_complete() {
        let pending =
            pending_decoded.context("libav decoder produced no timestamped source frame")?;
        let duration = last_duration.context("libav decoder produced no source-frame duration")?;
        emit_scheduled_frames(
            pending,
            duration,
            &mut active_scaler,
            &mut rgb,
            &mut schedule,
            source_time_base,
            sender,
            &mut previous_rgb,
            &mut selected,
            &proto,
            &mut counters,
        )?;
    }
    ensure!(
        schedule.is_complete(),
        "libav capture ended before its 30 planned frames"
    );
    if let Some(records) = records {
        ensure!(
            selected
                .as_ref()
                .is_some_and(|selected| !selected.is_empty()),
            "libav decoder produced no selected frames"
        );
        records.lock().unwrap()[capture_index] = selected;
    }
    metrics.decode = started.elapsed();
    if proto.probe {
        eprintln!(
            "[proto] cap={capture_index} start_s={start_s:.3} hw={} dt={} open={open_s:.4} seek={seek_s:.4} setup={setup_s:.4} send={:.4} receive={:.4} emit={:.4} total={:.4} packets={} decoded={} preroll={} hw_decoded={} transfers={}",
            proto.hwaccel.map(ProtoHw::label).unwrap_or("sw"),
            decoder_threads_used,
            counters.send_s,
            counters.receive_s,
            counters.emit_s,
            metrics.decode.as_secs_f64(),
            counters.packets,
            metrics.decoded_frames,
            metrics.preroll_frames,
            counters.hw_decoded,
            counters.transfers,
        );
    }
    Ok(metrics)
}

/// Open the native codec decoder, optionally with a shared hardware device.
/// Frame threading is tried first; if the hardware backend rejects it the open
/// is retried single-threaded (the prototype records the fallback).
fn open_proto_decoder(
    parameters: &ffmpeg::codec::Parameters,
    codec_id: ffmpeg::codec::Id,
    threads: usize,
    proto: &ProtoConfig,
    hw_device: Option<&Arc<ProtoHwDevice>>,
) -> anyhow::Result<ffmpeg::decoder::Video> {
    let codec = ffmpeg::codec::decoder::find(codec_id)
        .context("libav capture is unavailable: video decoder is unsupported")?;
    if proto.probe {
        eprintln!("[proto] codec={codec_id:?} native={}", codec.name());
        for index in 0.. {
            unsafe {
                let config = ffmpeg::ffi::avcodec_get_hw_config(codec.as_ptr(), index);
                if config.is_null() {
                    break;
                }
                eprintln!(
                    "[proto]   hw_config[{index}] device={} pix_fmt={} methods=0x{:x}",
                    device_type_name((*config).device_type),
                    pix_fmt_name((*config).pix_fmt),
                    (*config).methods,
                );
            }
        }
    }
    let attempt =
        |kind: threading::Type, count: usize| -> Result<ffmpeg::decoder::Video, ffmpeg::Error> {
            let mut context = ffmpeg::codec::context::Context::from_parameters(parameters.clone())?;
            if kind != threading::Type::None {
                context.set_threading(threading::Config { kind, count });
            }
            if let (Some(device), Some(hw)) = (hw_device, proto.hwaccel) {
                unsafe {
                    let context_ptr = context.as_mut_ptr();
                    (*context_ptr).hw_device_ctx = ffmpeg::ffi::av_buffer_ref(device.0);
                    PROTO_HW_FORMAT.with(|cell| cell.set(hw.pixel_format()));
                    (*context_ptr).get_format = Some(proto_get_format);
                }
            }
            Ok(context.decoder().open_as(codec)?.video()?)
        };
    // Prototype knob: VIMG_PROTO_THREAD_KIND=frame|slice|none overrides the
    // frame-threading default (slice threading + hwaccel compatibility check).
    let thread_kind = std::env::var("VIMG_PROTO_THREAD_KIND").ok();
    let (kind, count) = match thread_kind.as_deref() {
        Some("none") => (threading::Type::None, 0),
        Some("slice") => (threading::Type::Slice, threads.max(2)),
        _ => (threading::Type::Frame, threads),
    };
    match attempt(kind, count) {
        Ok(video) => Ok(video),
        Err(error) if hw_device.is_some() => {
            eprintln!("[proto] frame-threaded hw open failed ({error}); retrying single-threaded");
            attempt(threading::Type::None, 0).map_err(|error| {
                anyhow::anyhow!("libav capture is unavailable: hw decoder open failed: {error}")
            })
        }
        Err(error) => Err(anyhow::anyhow!(
            "libav capture is unavailable: video decoder open failed: {error}"
        )),
    }
}

#[allow(clippy::too_many_arguments)]
fn receive_frames(
    decoder: &mut ffmpeg::decoder::Video,
    scaler: &mut filter::Graph,
    decoded: &mut Video,
    rgb: &mut Video,
    schedule: &mut crate::command::frame_schedule::FrameSchedule,
    source_time_base: crate::command::frame_schedule::Rational,
    sender: &FrameSender,
    input_frame_index: &mut i64,
    previous_rgb: &mut Option<Arc<RgbImage>>,
    pending_decoded: &mut Option<PendingDecoded>,
    last_duration: &mut Option<i64>,
    packet_durations: &HashMap<i64, i64>,
    selected: &mut Option<Vec<SourceSelection>>,
    metrics: &mut CaptureMetrics,
    proto: &ProtoConfig,
    counters: &mut ProtoCounters,
) -> anyhow::Result<()> {
    let receive_started = Instant::now();
    let emit_before = counters.emit_s;
    let mut receive_error: Option<ffmpeg::Error> = None;
    loop {
        match decoder.receive_frame(decoded) {
            Ok(()) => {}
            Err(ffmpeg::Error::Other {
                errno: ffmpeg::util::error::EAGAIN,
            })
            | Err(ffmpeg::Error::Eof) => break,
            Err(error) => {
                receive_error = Some(error);
                break;
            }
        }
        metrics.decoded_frames += 1;
        let is_hw = proto
            .hwaccel
            .is_some_and(|hw| unsafe { (*decoded.as_ptr()).format == hw.pixel_format() });
        if is_hw {
            counters.hw_decoded += 1;
        }
        let pts = decoded
            .timestamp()
            .or_else(|| decoded.pts())
            .context("libav capture is unavailable: decoded frame has no timestamp")?;
        *input_frame_index += 1;
        // FFmpeg's input-side `-ss` begins the CFR filter at the first decoded
        // source timestamp at or after the planned start. libav seeking may expose
        // a few earlier display frames, which must remain preroll only. Skip them
        // before cloning: 272 preroll frames at ~3MB each is ~800MB of wasted
        // allocation + memcpy per run.
        if pts < schedule.source_pts_offset() {
            metrics.preroll_frames += 1;
            continue;
        }
        if let Some(pending) = pending_decoded.take() {
            let duration = pending.duration.unwrap_or(pts - pending.pts);
            ensure!(
                duration > 0,
                "libav decoder produced non-monotonic source timestamps"
            );
            *last_duration = Some(duration);
            emit_scheduled_frames(
                pending,
                duration,
                scaler,
                rgb,
                schedule,
                source_time_base,
                sender,
                previous_rgb,
                selected,
                proto,
                counters,
            )?;
            if schedule.is_complete() {
                break;
            }
        }
        let current = PendingDecoded {
            // Retain the decoder buffer without copying its full YUV planes.
            // Only frames without a packet duration need the next timestamp
            // before they can enter the scale and CFR selection pipeline.
            image: retain_frame(decoded)?,
            pts,
            input_frame_index: *input_frame_index,
            duration: packet_durations.get(&pts).copied(),
        };
        if let Some(duration) = current.duration {
            *last_duration = Some(duration);
            emit_scheduled_frames(
                current,
                duration,
                scaler,
                rgb,
                schedule,
                source_time_base,
                sender,
                previous_rgb,
                selected,
                proto,
                counters,
            )?;
            if schedule.is_complete() {
                break;
            }
        } else {
            *pending_decoded = Some(current);
        }
    }
    if let Some(error) = receive_error {
        eprintln!(
            "[proto]   cap={} receive_frame error: {error}",
            schedule.capture_index()
        );
    }
    // receive_s excludes the emit work measured inside emit_scheduled_frames.
    counters.receive_s += receive_started.elapsed().as_secs_f64() - (counters.emit_s - emit_before);
    Ok(())
}

struct PendingDecoded {
    image: Video,
    pts: i64,
    input_frame_index: i64,
    duration: Option<i64>,
}

fn retain_frame(frame: &Video) -> anyhow::Result<Video> {
    let mut retained = Video::empty();
    // Both AVFrames are live and distinct, and the destination is empty.
    // FFmpeg retains ref-counted buffers (or copies non-ref-counted data).
    let result = unsafe { ffmpeg::ffi::av_frame_ref(retained.as_mut_ptr(), frame.as_ptr()) };
    ensure!(
        result >= 0,
        "retaining decoded frame failed: {}",
        ffmpeg::Error::from(result)
    );
    Ok(retained)
}

#[allow(clippy::too_many_arguments)]
fn emit_scheduled_frames(
    current: PendingDecoded,
    duration: i64,
    scaler: &mut filter::Graph,
    rgb: &mut Video,
    schedule: &mut crate::command::frame_schedule::FrameSchedule,
    source_time_base: crate::command::frame_schedule::Rational,
    sender: &FrameSender,
    previous_rgb: &mut Option<Arc<RgbImage>>,
    selected: &mut Option<Vec<SourceSelection>>,
    proto: &ProtoConfig,
    counters: &mut ProtoCounters,
) -> anyhow::Result<()> {
    let emit_started = Instant::now();
    let scheduled = schedule.push(SourceFrame {
        input_frame_index: current.input_frame_index,
        pts: current.pts,
        duration,
    })?;
    // Hardware frames are downloaded (av_hwframe_transfer_data) only when the
    // frame actually needs to be scaled; preroll frames never reach this path.
    let is_hw = proto
        .hwaccel
        .is_some_and(|hw| unsafe { (*current.image.as_ptr()).format == hw.pixel_format() });
    let cpu_frame = if is_hw {
        // D3D11VA's transfer requires a destination pre-allocated in the hw
        // frames context sw_format (e.g. NV12); CUDA would allocate it itself.
        let mut cpu =
            hw_sw_frame(&current.image).context("proto hw frame has no hw frames context")?;
        let result = unsafe {
            ffmpeg::ffi::av_hwframe_transfer_data(cpu.as_mut_ptr(), current.image.as_ptr(), 0)
        };
        ensure!(
            result >= 0,
            "proto hw transfer failed: {}",
            ffmpeg::Error::from(result)
        );
        counters.transfers += 1;
        cpu
    } else {
        current.image
    };
    // Scale the current source frame once. The small RGB is retained as the
    // previous frame for CFR re-selection instead of the full-resolution YUV,
    // saving ~3MB resident per worker (9 workers ≈ 27MB).
    scaler
        .get("in")
        .context("libav scale filter has no input")?
        .source()
        // This frame is no longer needed here; the source may take ownership
        // of its buffer reference without copying the full-resolution planes.
        .add(&cpu_frame)?;
    receive_scaled_frame(scaler, rgb)?;
    let current_rgb = Arc::new(copy_rgb(rgb)?);
    for frame in scheduled {
        let image = if frame.input_frame_index == current.input_frame_index {
            &current_rgb
        } else {
            previous_rgb.as_ref().context(
                "libav frame schedule selected a previous source frame that was not retained",
            )?
        };
        if let Some(selected) = selected {
            selected.push(SourceSelection {
                source_pts: frame.source_pts,
                source_time_base: format!(
                    "{}/{}",
                    source_time_base.numerator, source_time_base.denominator
                ),
                input_frame_index: frame.input_frame_index,
            });
        }
        if let Some(dump_dir) = &proto.dump_dir {
            for slot in proto.dump_slots.clone() {
                dump_scheduled(dump_dir, slot, frame, image)?;
            }
        }
        sender
            .send(Ok(CaptureFrame {
                capture_index: frame.capture_index,
                animation_index: frame.animation_index,
                image: Arc::clone(image),
            }))
            .context("libav frame consumer stopped")?;
    }
    *previous_rgb = Some(current_rgb);
    counters.emit_s += emit_started.elapsed().as_secs_f64();
    Ok(())
}

fn receive_scaled_frame(scaler: &mut filter::Graph, rgb: &mut Video) -> anyhow::Result<()> {
    let mut output = scaler
        .get("out")
        .context("libav scale filter has no output")?;
    // buffersink moves a new reference into this AVFrame without unref'ing
    // its previous contents. The previous RGB pixels have already been copied
    // to RgbImage; release the old buffer before reusing the frame container.
    unsafe { ffmpeg::ffi::av_frame_unref(rgb.as_mut_ptr()) };
    output.sink().frame(rgb)?;
    Ok(())
}

fn dump_scheduled(
    dump_dir: &std::path::Path,
    slot: usize,
    frame: crate::command::frame_schedule::ScheduledFrame,
    image: &RgbImage,
) -> anyhow::Result<()> {
    use std::io::Write;
    std::fs::write(
        dump_dir.join(format!(
            "cap{:02}_anim{:02}.rgb",
            slot, frame.animation_index
        )),
        image.as_raw(),
    )?;
    let mut pts_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dump_dir.join(format!("pts_cap{slot:02}.txt")))?;
    writeln!(
        pts_file,
        "anim{:02} pts={}",
        frame.animation_index, frame.source_pts
    )?;
    Ok(())
}

fn production_scale_filter(
    decoder: &ffmpeg::decoder::Video,
    dimensions: (u32, u32),
    time_base: ffmpeg::Rational,
    graph_pix_fmt: &str,
) -> anyhow::Result<filter::Graph> {
    let mut graph = filter::Graph::new();
    // Capture windows already run in parallel. A tiny 160px scale does not
    // need a machine-sized filter pool for each of the nine workers.
    unsafe { (*graph.as_mut_ptr()).nb_threads = 1 };
    let args = format!(
        "video_size={}x{}:pix_fmt={}:time_base={}:pixel_aspect=1/1",
        decoder.width(),
        decoder.height(),
        graph_pix_fmt,
        time_base,
    );
    graph.add(
        &filter::find("buffer").context("libav scale filter is unavailable")?,
        "in",
        &args,
    )?;
    graph.add(
        &filter::find("buffersink").context("libav scale filter is unavailable")?,
        "out",
        "",
    )?;
    graph.output("in", 0)?.input("out", 0)?.parse(&format!(
        "scale=-1:{}:flags=bicubic,format=rgb24",
        dimensions.1
    ))?;
    graph.validate()?;
    Ok(graph)
}

fn copy_rgb(frame: &Video) -> anyhow::Result<RgbImage> {
    let width = frame.width() as usize;
    let height = frame.height() as usize;
    let row = width * 3;
    let stride = frame.stride(0);
    ensure!(stride >= row, "libav capture emitted an invalid RGB stride");
    let mut raw = vec![0; row * height];
    for index in 0..height {
        raw[index * row..(index + 1) * row]
            .copy_from_slice(&frame.data(0)[index * stride..index * stride + row]);
    }
    RgbImage::from_raw(width as u32, height as u32, raw)
        .context("libav capture emitted an invalid RGB frame")
}

#[cfg(test)]
mod frame_lifetime_tests {
    use super::*;

    #[test]
    fn pending_frame_survives_decoder_buffer_reuse() {
        let mut decoded = Video::new(ffmpeg::format::Pixel::YUV420P, 64, 32);
        decoded.data_mut(0).fill(73);
        decoded.set_pts(Some(42));
        let retained = retain_frame(&decoded).unwrap();
        assert_eq!(retained.data(0).as_ptr(), decoded.data(0).as_ptr());

        // A decoder reuses its AVFrame while the scheduler still holds the
        // preceding frame. Make it writable as FFmpeg does for shared buffers.
        let result = unsafe { ffmpeg::ffi::av_frame_make_writable(decoded.as_mut_ptr()) };
        assert!(result >= 0);
        decoded.data_mut(0).fill(99);
        decoded.set_pts(Some(43));
        drop(decoded);
        assert_eq!(retained.pts(), Some(42));
        assert!(retained.data(0).iter().all(|&value| value == 73));
    }

    fn rgb_graph() -> filter::Graph {
        ffmpeg::init().unwrap();
        let mut graph = filter::Graph::new();
        unsafe { (*graph.as_mut_ptr()).nb_threads = 1 };
        graph
            .add(
                &filter::find("buffer").unwrap(),
                "in",
                "video_size=64x32:pix_fmt=rgb24:time_base=1/20:pixel_aspect=1/1",
            )
            .unwrap();
        graph
            .add(&filter::find("buffersink").unwrap(), "out", "")
            .unwrap();
        graph
            .output("in", 0)
            .unwrap()
            .input("out", 0)
            .unwrap()
            // Exercise buffer replacement with a pass-through format filter
            // that is also present in the minimal production runtime.
            .parse("format=rgb24")
            .unwrap();
        graph.validate().unwrap();
        graph
    }

    #[test]
    fn repeated_selections_share_rgb_after_the_scaler_advances() {
        use crate::command::frame_schedule::{FrameSchedule, Rational};
        let mut graph = rgb_graph();
        let mut rgb = Video::empty();
        let mut previous = None;
        let ticks = Rational::new(1, 20);
        let mut schedule = FrameSchedule::new(0, ticks, 0, Rational::new(20, 1), 5).unwrap();
        let (tx, rx) = sync_channel(5);
        let sender = FrameSender {
            sender: Some(tx),
            ready: Arc::default(),
        };
        for (index, pts, duration, value) in [(0, 0, 2, 11), (1, 4, 1, 42)] {
            let mut image = Video::new(ffmpeg::format::Pixel::RGB24, 64, 32);
            image.data_mut(0).fill(value);
            image.set_pts(Some(pts));
            emit_scheduled_frames(
                PendingDecoded {
                    image,
                    pts,
                    input_frame_index: index,
                    duration: Some(duration),
                },
                duration,
                &mut graph,
                &mut rgb,
                &mut schedule,
                ticks,
                &sender,
                &mut previous,
                &mut None,
                &ProtoConfig::default(),
                &mut ProtoCounters::default(),
            )
            .unwrap();
        }
        drop(sender);
        let frames: Vec<_> = rx.into_iter().map(Result::unwrap).collect();
        assert_eq!(frames.len(), 5);
        assert!(Arc::ptr_eq(&frames[0].image, &frames[1].image));
        assert!(Arc::ptr_eq(&frames[0].image, &frames[2].image));
        assert_eq!(frames[0].image.as_raw()[0], 11);
        assert_eq!(frames[4].image.as_raw()[0], 42);
        assert!(Arc::ptr_eq(&frames[4].image, previous.as_ref().unwrap()));
    }

    #[test]
    fn replacing_scaled_output_releases_the_previous_buffer() {
        let mut graph = rgb_graph();
        let mut rgb = Video::new(ffmpeg::format::Pixel::RGB24, 64, 32);
        rgb.data_mut(0).fill(11);
        let previous = retain_frame(&rgb).unwrap();
        let previous_buffer = unsafe { (*previous.as_ptr()).buf[0] };
        assert_eq!(
            unsafe { ffmpeg::ffi::av_buffer_get_ref_count(previous_buffer) },
            2
        );
        let mut next = Video::new(ffmpeg::format::Pixel::RGB24, 64, 32);
        next.data_mut(0).fill(42);
        graph.get("in").unwrap().source().add(&next).unwrap();
        receive_scaled_frame(&mut graph, &mut rgb).unwrap();
        assert_eq!(
            unsafe { ffmpeg::ffi::av_buffer_get_ref_count(previous_buffer) },
            1
        );
        assert_eq!(previous.data(0)[0], 11);
        assert_eq!(rgb.data(0)[0], 42);
    }

    fn test_stream(count: usize) -> (Vec<FrameSender>, LibavCaptureAttempt) {
        let ready = Arc::new(FrameReady::default());
        let mut senders = Vec::new();
        let mut receivers = Vec::new();
        for _ in 0..count {
            let (sender, receiver) = sync_channel(2);
            senders.push(FrameSender {
                sender: Some(sender),
                ready: Arc::clone(&ready),
            });
            receivers.push(receiver);
        }
        ready.frames.lock().unwrap().receivers = receivers;
        (
            senders,
            LibavCaptureAttempt {
                workers: Vec::new(),
                records: None,
                ready,
            },
        )
    }

    #[test]
    fn interrupt_wakes_a_reader_before_the_first_frame() {
        let (senders, stream) = test_stream(2);
        let interrupt = stream.interrupt_handle().unwrap();
        let (done_tx, done_rx) = sync_channel(0);
        let reader = thread::spawn(move || {
            done_tx.send(()).unwrap();
            assert!(
                stream
                    .recv()
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("cancelled")
            );
            done_tx.send(()).unwrap();
        });
        done_rx.recv().unwrap();
        interrupt.interrupt();
        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        drop(senders);
        reader.join().unwrap();
    }

    #[test]
    fn ready_stream_wakes_for_data_and_disconnect_without_polling() {
        let (senders, stream) = test_stream(2);
        let (done_tx, done_rx) = sync_channel(1);
        let reader = thread::spawn(move || {
            for _ in 0..60 {
                stream.recv().unwrap();
            }
            assert!(stream.recv().is_err());
            done_tx.send(()).unwrap();
        });
        let writers: Vec<_> = senders
            .into_iter()
            .enumerate()
            .map(|(index, sender)| {
                thread::spawn(move || {
                    for animation_index in 0..30 {
                        sender
                            .send(Ok(CaptureFrame {
                                capture_index: index,
                                animation_index,
                                image: Arc::new(RgbImage::new(1, 1)),
                            }))
                            .unwrap();
                        thread::yield_now();
                    }
                })
            })
            .collect();
        done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        reader.join().unwrap();
        for writer in writers {
            writer.join().unwrap();
        }
    }

    #[test]
    fn ready_stream_wakes_on_worker_error_and_panic() {
        let (mut senders, stream) = test_stream(1);
        let sender = senders.pop().unwrap();
        let (done_tx, done_rx) = sync_channel(1);
        let reader = thread::spawn(move || {
            assert!(
                stream
                    .recv()
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("injected")
            );
            assert!(stream.recv().is_err());
            done_tx.send(()).unwrap();
        });
        let writer = thread::spawn(move || {
            let _sender = sender;
            _sender
                .send(Err(anyhow::anyhow!("injected error")))
                .unwrap();
            panic!("injected worker panic");
        });
        done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        reader.join().unwrap();
        assert!(writer.join().is_err());
    }

    #[test]
    fn cancelling_ready_stream_releases_a_full_channel() {
        let (mut senders, mut stream) = test_stream(1);
        let sender = senders.pop().unwrap();
        let (full_tx, full_rx) = sync_channel(1);
        let (stopped_tx, stopped_rx) = sync_channel(1);
        stream.workers.push(thread::spawn(move || {
            for _ in 0..2 {
                sender.send(Err(anyhow::anyhow!("queued"))).unwrap();
            }
            full_tx.send(()).unwrap();
            assert!(sender.send(Err(anyhow::anyhow!("blocked"))).is_err());
            stopped_tx.send(()).unwrap();
            Ok(CaptureMetrics::default())
        }));
        full_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        stream.interrupt_handle().unwrap().interrupt();
        stopped_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        drop(stream);
    }
}
