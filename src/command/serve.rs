#[cfg(all(windows, feature = "in-process-decode"))]
use super::native_drain::{CleanupFailure, FailureGeneration, NativeDrain};
use super::vcs::{PreviewInterrupts, PreviewRun};
mod delivery;
mod managed;
mod rpc;
#[rustfmt::skip]
mod wire;
use crate::{command, process::CommandExt};
use anyhow::{Context, ensure};
use delivery::{Delivery, DeliveryStatus, Receipt, Replies};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Child, Command as ProcessCommand, Stdio},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

const REQUEST_EVENT: &str = "vimg-gridthumb-request";
const CANCEL_EVENT: &str = "vimg-gridthumb-cancel";
const READY_EVENT: &str = "gridthumb-avif-ready";
const FAILED_EVENT: &str = "gridthumb-avif-failed";
const PING_EVENT: &str = "vimg-gridthumb-ping";
const SERVICE_READY_EVENT: &str = "gridthumb-service-ready";
const MAX_JOBS: usize = 10;
// Bump when the fixed preview's output contract changes. Legacy manifests
// remain readable by the plugin, but are not sufficient for server reuse.
const CACHE_PROFILE: &str = "vimg-preview-3x3-h160-n9-f30-crf30-v1";

#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq)]
enum Transport {
    Dds,
    Http,
}

/// Receive preview jobs from Yazi DDS or a local RustyFiles session.
#[derive(clap::Parser, Debug)]
pub struct Serve {
    /// HTTP uses a private stdin handshake and a fixed single-worker JPEG profile.
    #[arg(long, value_enum, default_value = "dds")]
    transport: Transport,
    /// Let the desktop control the DDS queue over stdin and stdout.
    #[arg(long)]
    managed_stdio: bool,
    /// Yazi CLI executable, matching the version of the running Yazi.
    #[arg(long, default_value = "ya")]
    pub ya: PathBuf,
    /// Concurrent previews; running and queued jobs together are capped at ten.
    #[arg(short, long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=10))]
    pub jobs: u8,
    /// Capture implementation fixed for every job in this service process.
    #[arg(long, value_enum, default_value_t = command::DEFAULT_CAPTURE_BACKEND)]
    pub capture_backend: command::CaptureBackendPolicy,
    /// CPU scheduling for the native Windows preview service.
    #[arg(long, value_enum, default_value_t = command::ServiceCpuPolicy::Auto)]
    pub cpu_policy: command::ServiceCpuPolicy,
}

/// Send a gridthumb job to the running service.
#[derive(clap::Parser, Debug)]
pub struct Send {
    /// Video file path.
    pub file: PathBuf,
    /// Output cache path.
    pub cache: PathBuf,
    /// Target Yazi instance to notify when the preview is ready.
    #[arg(long)]
    pub yazi_id: Option<String>,
    /// Source file size captured by the preview client.
    #[arg(long)]
    pub source_size: Option<u64>,
    /// Source modification time, as Unix seconds, captured by the preview client.
    #[arg(long)]
    pub source_modified_s: Option<u64>,
    /// Source duration in seconds captured by the preview client.
    #[arg(long)]
    pub duration_s: Option<f32>,
    /// Source video width captured by the preview client.
    #[arg(long)]
    pub width: Option<u32>,
    /// Source video height captured by the preview client.
    #[arg(long)]
    pub height: Option<u32>,
    /// Codec name of the selected video stream, captured by the preview client.
    #[arg(long)]
    pub codec: Option<String>,
    /// Numerator of the selected video stream's time base, captured by the preview client.
    #[arg(long)]
    pub source_time_base_numerator: Option<i32>,
    /// Denominator of the selected video stream's time base, captured by the preview client.
    #[arg(long)]
    pub source_time_base_denominator: Option<i32>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SourceDescriptor {
    size: u64,
    modified_s: u64,
}

#[derive(Clone, Debug)]
struct Job {
    file: PathBuf,
    cache: PathBuf,
    source: Option<SourceDescriptor>,
    media: Option<command::MediaDescriptor>,
    yazi_id: Option<String>,
    // An unnumbered F5 always renders, even if all numbered F5s have receipts.
    force_refresh: bool,
    refresh_ids: HashMap<String, u64>,
}

impl Job {
    #[cfg(test)]
    fn from_json(line: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(line).ok()?;
        Self::from_value(&value)
    }

    fn from_value(value: &serde_json::Value) -> Option<Self> {
        let source_size = value.get("source_size").and_then(serde_json::Value::as_u64);
        let source_modified_s = value
            .get("source_modified_s")
            .and_then(serde_json::Value::as_u64);
        let duration_s = value
            .get("duration_s")
            .and_then(serde_json::Value::as_f64)
            .map(|duration| duration as f32)
            .filter(|duration| duration.is_finite() && *duration > 0.0);
        let width = value
            .get("width")
            .and_then(serde_json::Value::as_u64)
            .and_then(|width| u32::try_from(width).ok())
            .filter(|width| *width > 0);
        let height = value
            .get("height")
            .and_then(serde_json::Value::as_u64)
            .and_then(|height| u32::try_from(height).ok())
            .filter(|height| *height > 0);
        let source_time_base = value
            .get("source_time_base_numerator")
            .and_then(serde_json::Value::as_i64)
            .and_then(|numerator| i32::try_from(numerator).ok())
            .filter(|numerator| *numerator > 0)
            .zip(
                value
                    .get("source_time_base_denominator")
                    .and_then(serde_json::Value::as_i64)
                    .and_then(|denominator| i32::try_from(denominator).ok())
                    .filter(|denominator| *denominator > 0),
            )
            .map(|(numerator, denominator)| {
                command::frame_schedule::Rational::new(numerator, denominator)
            });
        let codec = value
            .get("codec")
            .and_then(serde_json::Value::as_str)
            .filter(|codec| !codec.is_empty())
            .map(str::to_owned);
        Some(Self {
            file: PathBuf::from(value.get("file")?.as_str()?),
            cache: PathBuf::from(value.get("cache")?.as_str()?),
            source: source_size
                .zip(source_modified_s)
                .map(|(size, modified_s)| SourceDescriptor { size, modified_s }),
            media: (duration_s.is_some()
                || width.is_some()
                || height.is_some()
                || source_time_base.is_some()
                || codec.is_some())
            .then_some(command::MediaDescriptor {
                timing: Default::default(),
                duration_s,
                width,
                height,
                codec,
                source_time_base,
            }),
            yazi_id: value
                .get("yazi_id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            refresh_ids: HashMap::new(),
            force_refresh: value.get("refresh").and_then(serde_json::Value::as_bool) == Some(true),
        })
    }

    fn is_refresh(&self) -> bool {
        self.force_refresh || !self.refresh_ids.is_empty()
    }

    fn inherit_refresh(&mut self, previous: &mut Job) {
        self.force_refresh |= previous.force_refresh;
        for (sender, number) in previous.refresh_ids.drain() {
            self.refresh_ids.entry(sender).or_insert(number);
        }
    }

    fn file_name(&self) -> &str {
        self.file
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("?")
    }
}

#[derive(Default)]
struct QueueState {
    control: Option<Box<managed::Control>>,
    #[cfg(all(windows, feature = "in-process-decode"))]
    native_drain: Option<NativeService>,
    #[cfg(all(windows, feature = "in-process-decode"))]
    recovery_tasks: VecDeque<RecoveryTask>,
    // Each frozen validation owns a distinct Arc, even for the same path.
    // Its numbered notifications remain withdrawable until the disk check finishes.
    #[cfg(all(windows, feature = "in-process-decode"))]
    checking_deliveries: HashSet<(Arc<Path>, String, u64)>,
    // A rejected arrival can be newer than the sender's still-running delivery.
    // Keep its replay receipt separate from the identity used at completion.
    rejected_deliveries: HashMap<String, Delivery>,
    deliveries: HashMap<String, Delivery>,
    // Reserved cache keys in DDS arrival order, including a request awaiting a probe.
    admission_order: VecDeque<PathBuf>,
    // Legacy/batch requests remain subscribed until completion. Interactive
    // clients opt into one replaceable preview interest per Yazi instance.
    subscribers: HashMap<PathBuf, HashSet<String>>,
    previews: HashMap<String, PathBuf>,
    queued: HashMap<PathBuf, Job>,
    active: HashMap<PathBuf, ActiveJob>,
    // A refresh, or renewed interest in a cancelling run, waits for cleanup.
    reruns: HashMap<PathBuf, Job>,
}

#[cfg(all(windows, feature = "in-process-decode"))]
struct NativeService {
    drain: Arc<NativeDrain>,
    // Only a fresh admission after removal replaces this cell. A worker
    // waking from an earlier wait keeps the original terminal result.
    failure: FailureGeneration,
    probing: bool,
    // Its slot is reserved at arrival; its fault generation is decided by the probe.
    pending: Option<Admission>,
}

#[cfg(all(windows, feature = "in-process-decode"))]
impl NativeService {
    fn pending_successor(&self) -> Option<&Path> {
        self.pending
            .as_ref()
            .filter(|request| request.reserves_successor)
            .map(|request| request.job.cache.as_path())
    }
}

struct ActiveJob {
    run: Arc<PreviewRun>,
    observed: Option<managed::Running>,
    #[cfg(all(windows, feature = "in-process-decode"))]
    job: Option<Job>,
    // Its subscribers already have a terminal outcome. New interest
    // must run after this worker unwinds, even for an ordinary reselection.
    retired: bool,
}

impl ActiveJob {
    fn needs_successor(&self, job: &Job) -> bool {
        job.is_refresh() || self.retired || self.run.is_cancelled()
    }
}

enum ServiceTask {
    Process(Job),
    #[cfg(all(windows, feature = "in-process-decode"))]
    CheckCleanup(CleanupWaiters),
}

#[cfg(all(windows, feature = "in-process-decode"))]
enum RecoveryTask {
    Check(CleanupWaiters),
    RunSuccessor(PathBuf),
}

#[cfg(all(windows, feature = "in-process-decode"))]
struct CleanupWaiters {
    job: Job,
    error: Arc<str>,
    check: Option<Arc<Path>>,
    recipients: Recipients,
}

struct Recipients {
    unnumbered: HashSet<String>,
    numbered: HashMap<String, u64>,
}

impl Recipients {
    fn into_delivery(mut self) -> (Vec<String>, HashMap<String, u64>) {
        self.unnumbered.extend(self.numbered.keys().cloned());
        (self.unnumbered.into_iter().collect(), self.numbered)
    }
}

#[cfg(all(windows, feature = "in-process-decode"))]
impl CleanupWaiters {
    fn resolve(
        mut self,
        scheduler: &Scheduler,
        policy: command::CaptureBackendPolicy,
    ) -> (Job, ServiceCompletion) {
        let outcome = if self.check.is_some() && cache_is_current(&self.job, policy) {
            ServiceJobOutcome::Reused
        } else {
            ServiceJobOutcome::Failed(self.error.to_string())
        };
        let mut state = scheduler.state.lock().unwrap();
        if let Some(control) = &mut state.control {
            control.checking = None;
            control.record(&self.job.file, None, &outcome);
        }
        if let Some(check) = self.check {
            let status = outcome.delivery_status();
            self.recipients.numbered.retain(|id, number| {
                let key = (Arc::clone(&check), id.clone(), *number);
                if !state
                    .checking_deliveries
                    .get(&key)
                    .is_some_and(|(owner, ..)| Arc::ptr_eq(owner, &check))
                {
                    return false;
                }
                state.checking_deliveries.remove(&key);
                if let Some(record) = state.deliveries.get_mut(id)
                    && record.number == *number
                    && record.cache == self.job.cache
                    && matches!(record.status, DeliveryStatus::CheckingCache)
                {
                    record.finish(status.clone());
                }
                true
            });
        }
        drop(state);
        let (subscribers, delivery_numbers) = self.recipients.into_delivery();
        (
            self.job,
            ServiceCompletion {
                outcome,
                subscribers,
                delivery_numbers,
            },
        )
    }
}

struct Scheduler {
    state: Mutex<QueueState>,
    ready: Condvar,
}

struct Admission {
    job: Job,
    latest: bool,
    delivery: Option<(u64, Replies)>,
    #[cfg(all(windows, feature = "in-process-decode"))]
    reserves_successor: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SubmitResult {
    Queued,
    Shared,
    Busy,
    Cancelled,
    #[cfg(all(windows, feature = "in-process-decode"))]
    Probing,
}

impl SubmitResult {
    fn protocol(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Shared => "shared",
            Self::Busy => "busy",
            Self::Cancelled => "cancelled",
            #[cfg(all(windows, feature = "in-process-decode"))]
            Self::Probing => "probing",
        }
    }
}

impl Scheduler {
    #[cfg(all(windows, feature = "in-process-decode"))]
    fn enable_native_drain(self: &Arc<Self>) -> std::io::Result<()> {
        let recovery = Arc::downgrade(self);
        let scheduler = Arc::downgrade(self);
        let drain = NativeDrain::start(
            move |cache, fault| {
                if let Some(scheduler) = scheduler.upgrade() {
                    let mut state = scheduler.state.lock().unwrap();
                    state.finish(cache, &ServiceJobOutcome::Cancelled);
                    if let Some(fault) = fault {
                        state
                            .native_drain
                            .as_ref()
                            .unwrap()
                            .failure
                            .set(fault.clone())
                            .unwrap();
                        state.freeze_cleanup_waiters(&fault);
                    }
                    scheduler.ready.notify_one();
                }
            },
            move |generation, removed| {
                if let Some(scheduler) = recovery.upgrade() {
                    scheduler.finish_probe(&generation, removed);
                }
            },
        )?;
        self.state.lock().unwrap().native_drain = Some(NativeService {
            drain,
            failure: Arc::default(),
            probing: false,
            pending: None,
        });
        Ok(())
    }

    fn submit(&self, job: Job) -> SubmitResult {
        self.submit_inner(job, false)
    }

    fn submit_inner(&self, job: Job, latest: bool) -> SubmitResult {
        self.submit_admission(Admission {
            job,
            latest,
            delivery: None,
            #[cfg(all(windows, feature = "in-process-decode"))]
            reserves_successor: false,
        })
    }

    fn replace_interest(
        state: &mut QueueState,
        job: &Job,
        latest: bool,
    ) -> Option<PreviewInterrupts> {
        if latest
            && let Some(id) = &job.yazi_id
            && state
                .previews
                .get(id)
                .is_some_and(|cache| cache != &job.cache)
        {
            state.withdraw_interest(id)
        } else {
            None
        }
    }

    fn submit_admission(&self, mut admission: Admission) -> SubmitResult {
        let mut state = self.state.lock().unwrap();
        if let Some((result, status)) = admission.replay(&mut state) {
            drop(state);
            if let Some(status) = status {
                let (number, replies) = admission.delivery.unwrap();
                replies.receipt(admission.job.yazi_id.as_deref().unwrap(), number, &status);
            }
            return result;
        }

        if state.control.as_ref().is_some_and(|c| !c.accepting) {
            let receipt = admission.record(&mut state, DeliveryStatus::Busy);
            drop(state);
            if let Some(reply) = receipt {
                reply.send();
            }
            return SubmitResult::Busy;
        }

        let interrupt = Self::replace_interest(&mut state, &admission.job, admission.latest);
        let mut displaced = None;
        let (result, receipt) = self.reserve_and_submit(&mut state, admission, &mut displaced);
        // A reselection can move existing work ahead of a pending probe, or
        // an eviction can release the worker without adding a new job.
        #[cfg(all(windows, feature = "in-process-decode"))]
        if state.native_drain.as_ref().is_some_and(|n| n.probing) {
            self.ready.notify_one();
        }
        let managed = state.control.is_some();
        drop(state);
        if let Some(handle) = interrupt {
            handle.interrupt();
        }
        if let Some(reply) = displaced {
            reply.send();
        }
        if let Some(reply) = receipt {
            service_log(
                managed,
                format_args!("[serve] DDS request: {}", result.protocol()),
            );
            reply.send();
        }
        result
    }

    fn reserve_and_submit(
        &self,
        state: &mut QueueState,
        mut admission: Admission,
        displaced: &mut Option<Receipt>,
    ) -> (SubmitResult, Option<Receipt>) {
        #[cfg(all(windows, feature = "in-process-decode"))]
        let replacing_pending = if let Some(mut previous) =
            state.native_drain.as_mut().and_then(|native| {
                native.pending.take_if(|pending| {
                    admission.latest
                        && pending.latest
                        && admission.job.yazi_id == pending.job.yazi_id
                })
            }) {
            if previous.job.cache == admission.job.cache {
                admission.reserves_successor = previous.reserves_successor;
                admission.job.inherit_refresh(&mut previous.job);
            } else {
                state.release_if_idle(&previous.job.cache);
            }
            if previous.delivery.is_some() {
                *displaced = previous.record(state, DeliveryStatus::Cancelled);
            }
            true
        } else {
            false
        };

        if !state.reserve(&admission.job.cache, displaced) {
            let receipt = admission.record(state, DeliveryStatus::Busy);
            return (SubmitResult::Busy, receipt);
        }
        #[cfg(all(windows, feature = "in-process-decode"))]
        let awaiting_probe = state.native_drain.as_ref().is_some_and(|native| {
            replacing_pending
                || (!native.probing
                    && native.failure.get().is_some()
                    && native.drain.request_probe(&native.failure))
        });
        #[cfg(not(all(windows, feature = "in-process-decode")))]
        let awaiting_probe = false;
        // A probing or unnumbered selection keeps the previous numbered receipt
        // available for exact retries. Cache-only withdrawals now belong to the new selection.
        if awaiting_probe || admission.delivery.is_none() {
            admission.supersede_previous_selection(state);
        }
        state.prioritize_arrival(&admission, awaiting_probe);
        #[cfg(all(windows, feature = "in-process-decode"))]
        if awaiting_probe {
            admission.reserves_successor |= state
                .active
                .get(&admission.job.cache)
                .is_some_and(|active| active.needs_successor(&admission.job));
            let native = state.native_drain.as_mut().unwrap();
            native.probing = true;
            native.pending = Some(admission);
            return (SubmitResult::Probing, None);
        }
        self.apply_admission(state, admission)
    }

    #[cfg(all(windows, feature = "in-process-decode"))]
    fn finish_probe(&self, generation: &FailureGeneration, removed: bool) {
        let mut state = self.state.lock().unwrap();
        let Some(native) = &mut state.native_drain else {
            return;
        };
        if !Arc::ptr_eq(&native.failure, generation) {
            return;
        }
        native.probing = false;
        if state.stopping() {
            self.ready.notify_all();
            return;
        }
        if removed {
            state.native_drain.as_mut().unwrap().failure = Arc::default();
            // Freeze only work admitted to the old generation. Keep the
            // pending request's reserved position through this transition.
            state.freeze_cleanup_waiters(generation.get().unwrap());
        }
        self.ready.notify_one();
        if let Some(request) = state.native_drain.as_mut().unwrap().pending.take() {
            let (result, receipt) = self.apply_admission(&mut state, request);
            let managed = state.control.is_some();
            drop(state);
            if let Some(reply) = receipt {
                service_log(
                    managed,
                    format_args!("[serve] DDS request: {}", result.protocol()),
                );
                reply.send();
            }
        }
    }

    // The arrival has already reserved its position. Materializing it must
    // neither promote the key nor evict a later arrival.
    fn apply_admission(
        &self,
        state: &mut QueueState,
        mut admission: Admission,
    ) -> (SubmitResult, Option<Receipt>) {
        let receipt = admission.record(state, DeliveryStatus::Accepted);
        let mut job = admission.job;
        add_subscriber(state, &job, admission.latest);
        let result = if let Some(queued) = state
            .queued
            .get_mut(&job.cache)
            .or_else(|| state.reruns.get_mut(&job.cache))
        {
            if job.is_refresh() {
                job.inherit_refresh(queued);
                *queued = job;
            }
            SubmitResult::Shared
        } else if let Some(active) = state.active.get(&job.cache) {
            if active.needs_successor(&job) {
                state.reruns.insert(job.cache.clone(), job);
            }
            SubmitResult::Shared
        } else {
            state.queued.insert(job.cache.clone(), job);
            self.ready.notify_one();
            SubmitResult::Queued
        };
        (result, receipt)
    }

    fn cancel_preview(&self, id: &str, cache: &Path, request_id: Option<u64>) {
        let mut state = self.state.lock().unwrap();
        #[cfg(all(windows, feature = "in-process-decode"))]
        if let Some(native) = &mut state.native_drain
            && let Some(pending) = &native.pending
            && pending.latest
            && pending.job.yazi_id.as_deref() == Some(id)
            && pending.job.cache == cache
            && request_id.is_none_or(|n| {
                pending
                    .delivery
                    .as_ref()
                    .is_some_and(|(number, _)| n == *number)
            })
        {
            let mut pending = native.pending.take().unwrap();
            let interrupt = state.withdraw_interest(id);
            state.release_if_idle(cache);
            let receipt = pending.record(&mut state, DeliveryStatus::Cancelled);
            self.ready.notify_one();
            drop(state);
            if let Some(reply) = receipt {
                reply.send();
            }
            if let Some(handle) = interrupt {
                handle.interrupt();
            }
            return;
        }
        let current_preview = state
            .previews
            .get(id)
            .is_some_and(|current| current == cache);
        #[cfg(all(windows, feature = "in-process-decode"))]
        if state.withdraw_cache_check(id, cache, request_id) && request_id.is_some() {
            // A newer selection may already own this sender's preview at the same path.
            return;
        }
        if let Some(rejected) = state.rejected_deliveries.get_mut(id)
            && rejected.matches_cancel(cache, request_id)
        {
            rejected.finish(DeliveryStatus::Cancelled);
            if request_id.is_some() {
                return;
            }
        }
        // A legacy cancellation of the live preview goes straight to withdraw_interest.
        // A numbered cancellation can address a receipt that no longer owns that preview.
        if request_id.is_some() || !current_preview {
            let delivery = state
                .deliveries
                .get_mut(id)
                .filter(|d| d.matches_cancel(cache, request_id));
            if request_id.is_some() && delivery.is_none() {
                return;
            }
            if let Some(delivery) = delivery
                && !matches!(delivery.status, DeliveryStatus::Accepted)
            {
                if matches!(
                    delivery.status,
                    DeliveryStatus::Ready | DeliveryStatus::Busy
                ) {
                    delivery.finish(DeliveryStatus::Cancelled);
                }
                return;
            }
        }
        let interrupt = if current_preview {
            state.withdraw_interest(id)
        } else {
            None
        };
        drop(state);
        if let Some(handle) = interrupt {
            handle.interrupt();
        }
    }

    fn next_task(&self) -> Option<ServiceTask> {
        let mut state = self.state.lock().unwrap();
        let mut job = loop {
            if state.stopping() {
                return None;
            }
            let paused = state.control.as_ref().is_some_and(|c| c.paused);
            #[cfg(all(windows, feature = "in-process-decode"))]
            if let Some(task) = state.next_recovery_task(paused) {
                match task {
                    RecoveryTask::Check(waiters) => {
                        if let Some(control) = &mut state.control {
                            control.checking = Some(waiters.job.file.clone());
                        }
                        return Some(ServiceTask::CheckCleanup(waiters));
                    }
                    RecoveryTask::RunSuccessor(key) => {
                        if let Some(job) = state.dequeue_recovery_successor(key) {
                            break job;
                        }
                        // The successor was withdrawn or evicted before its turn.
                        continue;
                    }
                }
            }
            if paused {
                state = self.ready.wait(state).unwrap();
                continue;
            }
            let QueueState {
                admission_order,
                queued,
                #[cfg(all(windows, feature = "in-process-decode"))]
                native_drain,
                ..
            } = &mut *state;
            #[cfg(all(windows, feature = "in-process-decode"))]
            let successor = native_drain
                .as_ref()
                .and_then(NativeService::pending_successor);
            #[cfg(not(all(windows, feature = "in-process-decode")))]
            let successor: Option<&Path> = None;
            if let Some(job) = admission_order
                .iter()
                .rev()
                .take_while(|key| Some(key.as_path()) != successor)
                .find_map(|key| queued.remove(key))
            {
                break job;
            }
            state = self.ready.wait(state).unwrap();
        };
        if job.is_refresh() {
            // Keep the F5 that queued this render even if the sender has since
            // reselected it, and include the other clients it will satisfy.
            // Refreshes admitted after dequeue belong to a successor.
            for (sender, delivery) in &state.deliveries {
                if delivery.refresh
                    && matches!(delivery.status, DeliveryStatus::Accepted)
                    && delivery.cache == job.cache
                {
                    job.refresh_ids.insert(sender.clone(), delivery.number);
                }
            }
        }
        let run = PreviewRun::for_service();
        #[cfg(all(windows, feature = "in-process-decode"))]
        let run = {
            let mut run = run;
            run.native = state
                .native_drain
                .as_ref()
                .map(|native| native.drain.next(Arc::clone(&native.failure)));
            run
        };
        #[cfg(all(windows, feature = "in-process-decode"))]
        let native_job = run.native.as_ref().map(|_| job.clone());
        let observed = state.control.as_ref().map(|_| managed::Running::new(&job));
        state.active.insert(
            job.cache.clone(),
            ActiveJob {
                run: Arc::new(run),
                observed,
                #[cfg(all(windows, feature = "in-process-decode"))]
                job: native_job,
                retired: false,
            },
        );
        Some(ServiceTask::Process(job))
    }

    #[cfg(test)]
    fn next(&self) -> Job {
        match self.next_task().unwrap() {
            ServiceTask::Process(job) => job,
            #[cfg(all(windows, feature = "in-process-decode"))]
            ServiceTask::CheckCleanup(..) => panic!("expected a render job"),
        }
    }
    #[cfg(test)]
    fn finish(&self, cache: &Path) -> Vec<String> {
        self.finish_job(cache, &ServiceJobOutcome::Published).0
    }

    fn finish_job(
        &self,
        cache: &Path,
        outcome: &ServiceJobOutcome,
    ) -> (Vec<String>, HashMap<String, u64>) {
        let mut state = self.state.lock().unwrap();
        let result = state.finish(cache, outcome);
        if !state.queued.is_empty() {
            self.ready.notify_one();
        }
        result
    }
}

impl QueueState {
    #[cfg(all(windows, feature = "in-process-decode"))]
    fn next_recovery_task(&mut self, paused: bool) -> Option<RecoveryTask> {
        if !paused {
            return self.recovery_tasks.pop_front();
        }
        let index = self
            .recovery_tasks
            .iter()
            .position(|task| matches!(task, RecoveryTask::Check(_)))?;
        self.recovery_tasks.remove(index)
    }

    #[cfg(all(windows, feature = "in-process-decode"))]
    fn dequeue_recovery_successor(&mut self, successor: PathBuf) -> Option<Job> {
        if !self.queued.contains_key(&successor) {
            return None;
        }
        for key in self.admission_order.iter().rev() {
            // Newer arrivals can run first, unless their publication could
            // change what a frozen validation for that same cache will read.
            if *key != successor && self.recovery_tasks.iter().any(
                |task| matches!(task, RecoveryTask::Check(waiters) if waiters.job.cache == *key),
            ) {
                continue;
            }
            if let Some(job) = self.queued.remove(key) {
                if *key != successor {
                    self.recovery_tasks
                        .push_front(RecoveryTask::RunSuccessor(successor));
                }
                return Some(job);
            }
        }
        None
    }

    #[cfg(all(windows, feature = "in-process-decode"))]
    fn withdraw_cache_check(
        &mut self,
        sender: &str,
        cache: &Path,
        request_id: Option<u64>,
    ) -> bool {
        if self.checking_deliveries.is_empty() {
            return false;
        }
        let current = self.deliveries.get_mut(sender).filter(|d| {
            d.matches_cancel(cache, request_id) && matches!(d.status, DeliveryStatus::CheckingCache)
        });
        let Some(number) = request_id.or_else(|| current.as_ref().map(|d| d.number)) else {
            return false;
        };
        if !self
            .checking_deliveries
            .remove(&(Arc::from(cache), sender.to_owned(), number))
        {
            return false;
        }
        if let Some(record) = current {
            record.finish(DeliveryStatus::Cancelled);
        }
        true
    }

    fn prioritize_arrival(&mut self, admission: &Admission, awaiting_probe: bool) {
        let cache = &admission.job.cache;
        if self.admission_order.back() == Some(cache) {
            return;
        }
        if !admission.latest {
            let Some(active) = self.active.get(cache) else {
                return;
            };
            // Even an ordinary batch request may need a successor if the
            // active job loses its last subscriber while the probe is running.
            if self.reruns.contains_key(cache)
                || (!awaiting_probe && !active.needs_successor(&admission.job))
            {
                return;
            }
            #[cfg(all(windows, feature = "in-process-decode"))]
            if self
                .native_drain
                .as_ref()
                .and_then(|native| native.pending.as_ref())
                .is_some_and(|earlier| earlier.job.cache == *cache && earlier.reserves_successor)
            {
                return;
            }
        }
        let index = self
            .admission_order
            .iter()
            .position(|key| key == cache)
            .unwrap();
        let reserved = self.admission_order.remove(index).unwrap();
        self.admission_order.push_back(reserved);
    }

    fn reserve(&mut self, cache: &Path, _displaced: &mut Option<Receipt>) -> bool {
        if self.admission_order.iter().any(|key| key == cache) {
            return true;
        }

        #[cfg(all(windows, feature = "in-process-decode"))]
        let fault_key = self
            .native_drain
            .as_ref()
            .and_then(|native| native.failure.get())
            .map(|fault| &fault.key);
        #[cfg(not(all(windows, feature = "in-process-decode")))]
        let fault_key: Option<&PathBuf> = None;
        let reserved_elsewhere =
            fault_key.is_some_and(|key| key != cache && !self.admission_order.contains(key));
        if self.admission_order.len() + usize::from(reserved_elsewhere) >= MAX_JOBS {
            let Some(index) = self
                .admission_order
                .iter()
                .position(|key| Some(key) != fault_key && !self.active.contains_key(key))
            else {
                return false;
            };
            let evicted = self.admission_order.remove(index).unwrap();
            self.discard_queued(&evicted);
            self.finish_subscribers(&evicted, DeliveryStatus::Busy);
            #[cfg(all(windows, feature = "in-process-decode"))]
            if let Some(mut pending) = self.native_drain.as_mut().and_then(|native| {
                native
                    .pending
                    .take_if(|request| request.job.cache == evicted)
            }) {
                *_displaced = pending.record(self, DeliveryStatus::Busy);
            }
        }
        self.admission_order.push_back(cache.to_owned());
        true
    }

    fn discard_queued(&mut self, cache: &Path) {
        if let Some(job) = self.queued.remove(cache)
            && let Some(control) = &mut self.control
        {
            control.record(&job.file, None, &ServiceJobOutcome::Cancelled);
        }
        self.reruns.remove(cache);
        #[cfg(all(windows, feature = "in-process-decode"))]
        self.recovery_tasks
            .retain(|task| !matches!(task, RecoveryTask::RunSuccessor(key) if key == cache));
    }

    fn release_if_idle(&mut self, cache: &Path) {
        #[cfg(all(windows, feature = "in-process-decode"))]
        if self
            .native_drain
            .as_ref()
            .and_then(|native| native.pending.as_ref())
            .is_some_and(|request| request.job.cache == cache)
        {
            return;
        }
        if !self.active.contains_key(cache) && !self.queued.contains_key(cache) {
            self.admission_order.retain(|key| key != cache);
        }
    }

    fn finish(
        &mut self,
        cache: &Path,
        outcome: &ServiceJobOutcome,
    ) -> (Vec<String>, HashMap<String, u64>) {
        if let Some(active) = self.active.remove(cache)
            && !active.retired
            && let Some(observed) = active.observed
            && let Some(control) = &mut self.control
        {
            control.record(&observed.file, Some(observed.elapsed_ms()), outcome);
        }
        if let Some(next_job) = self.reruns.remove(cache) {
            self.queued.insert(next_job.cache.clone(), next_job);
            return (Vec::new(), HashMap::new());
        }
        self.release_if_idle(cache);
        self.finish_subscribers(cache, outcome.delivery_status())
            .into_delivery()
    }

    fn finish_subscribers(&mut self, cache: &Path, status: DeliveryStatus) -> Recipients {
        let mut recipients = Recipients {
            unnumbered: self.subscribers.remove(cache).unwrap_or_default(),
            numbered: HashMap::new(),
        };
        self.previews.retain(|id, current| {
            if current != cache {
                return true;
            }
            if let Some(d) = self.deliveries.get_mut(id)
                && d.cache == cache
                && matches!(d.status, DeliveryStatus::Accepted)
            {
                d.finish(status.clone());
                recipients.numbered.insert(id.clone(), d.number);
            } else {
                recipients.unnumbered.insert(id.clone());
            }
            false
        });
        recipients
    }

    fn withdraw_interest(&mut self, id: &str) -> Option<PreviewInterrupts> {
        let cache = self.previews.remove(id)?;
        if let Some(delivery) = self.deliveries.get_mut(id)
            && delivery.cache == cache
            && matches!(delivery.status, DeliveryStatus::Accepted)
        {
            delivery.finish(DeliveryStatus::Cancelled);
        }
        if self.subscribers.contains_key(&cache)
            || self.previews.values().any(|current| current == &cache)
        {
            return None;
        }
        self.discard_queued(&cache);
        self.release_if_idle(&cache);
        let active = self.active.get(&cache)?;
        #[cfg(all(windows, feature = "in-process-decode"))]
        if let Some(pending) = self.native_drain.as_mut().and_then(|n| n.pending.as_mut())
            && pending.job.cache == cache
        {
            pending.reserves_successor = true;
        }
        if active.retired {
            return None;
        }
        active.run.cancel()
    }

    #[cfg(all(windows, feature = "in-process-decode"))]
    fn freeze_cleanup_waiters(&mut self, fault: &CleanupFailure) {
        let error: Arc<str> = fault.to_string().into();
        // All previously admitted jobs retire here, including any queued successor.
        self.recovery_tasks
            .retain(|task| matches!(task, RecoveryTask::Check(_)));
        let successor = self
            .native_drain
            .as_ref()
            .and_then(NativeService::pending_successor)
            .map(Path::to_owned);
        let order = self.admission_order.clone();
        let mut retiring = Vec::new();
        for (cache, active) in &mut self.active {
            // A queued refresh owns the current subscribers of the active key.
            if let Some(job) = self.reruns.remove(cache).or(active.job.take()) {
                retiring.push(job);
            }
            active.retired = true;
        }
        for job in retiring {
            self.freeze_job(job, fault, &error);
        }
        for key in order.into_iter().rev() {
            if let Some(job) = self.queued.remove(&key) {
                self.freeze_job(job, fault, &error);
            }
            // The same key's old deliveries precede its successor. Older keys
            // keep their fault generation but take their turn after that one job.
            if successor.as_ref() == Some(&key) {
                self.recovery_tasks
                    .push_back(RecoveryTask::RunSuccessor(key));
            }
        }
    }

    #[cfg(all(windows, feature = "in-process-decode"))]
    fn freeze_job(&mut self, job: Job, fault: &CleanupFailure, error: &Arc<str>) {
        self.release_if_idle(&job.cache);
        let check: Option<Arc<Path>> =
            (job.cache != fault.key && !job.force_refresh).then(|| Arc::from(job.cache.as_path()));
        let status = if check.is_some() {
            DeliveryStatus::CheckingCache
        } else {
            DeliveryStatus::Failed(Arc::clone(error))
        };
        let recipients = self.finish_subscribers(&job.cache, status);
        if let Some(check) = &check {
            for (sender, number) in &recipients.numbered {
                self.checking_deliveries
                    .replace((Arc::clone(check), sender.clone(), *number));
            }
        }
        if !recipients.unnumbered.is_empty() || !recipients.numbered.is_empty() {
            self.recovery_tasks
                .push_back(RecoveryTask::Check(CleanupWaiters {
                    job,
                    check,
                    error: Arc::clone(error),
                    recipients,
                }));
        }
    }
}

fn add_subscriber(state: &mut QueueState, job: &Job, latest: bool) {
    if let Some(yazi_id) = &job.yazi_id {
        if latest {
            state.previews.insert(yazi_id.clone(), job.cache.clone());
        } else {
            state
                .subscribers
                .entry(job.cache.clone())
                .or_default()
                .insert(yazi_id.clone());
        }
    } else {
        // An anonymous batch job is still requested work, not an orphan.
        state.subscribers.entry(job.cache.clone()).or_default();
    }
}

impl Serve {
    pub fn run(self) -> anyhow::Result<()> {
        if self.transport == Transport::Http {
            ensure!(
                !self.managed_stdio,
                "--managed-stdio requires DDS transport"
            );
            return rpc::run();
        }
        let Some(_instance) = super::service_instance::acquire()
            .context("Cannot acquire the gridthumb preview service instance lock")?
        else {
            ensure!(
                !self.managed_stdio,
                "A gridthumb preview service is already running"
            );
            println!("[serve] A gridthumb preview service is already running; exiting");
            return Ok(());
        };
        self.configure_cpu_policy();
        let scheduler = self.scheduler();
        if self.managed_stdio {
            return managed::run(&self, &scheduler);
        }
        for worker_id in 1..=usize::from(self.jobs) {
            self.start_worker(&scheduler, worker_id)?;
        }

        println!(
            "[serve] Started {} workers; capacity {MAX_JOBS} running + queued jobs; waiting for Yazi DDS",
            self.jobs
        );
        let (replies, _) = Replies::start(&self.ya, None)?;
        let stdout = subscribe(&self.ya, &scheduler)?.unwrap();
        receive_yazi_requests(&scheduler, &self.ya, replies, stdout)
    }

    fn start_worker(
        &self,
        scheduler: &Arc<Scheduler>,
        worker_id: usize,
    ) -> anyhow::Result<thread::JoinHandle<()>> {
        let scheduler = Arc::clone(scheduler);
        let capture_backend = self.capture_backend;
        let ya = self.ya.clone();
        thread::Builder::new()
            .name(format!("gridthumb-worker-{worker_id}"))
            .spawn(move || worker(worker_id, scheduler, capture_backend, ya))
            .context("Cannot start a gridthumb service worker")
    }

    fn scheduler(&self) -> Arc<Scheduler> {
        let scheduler = Arc::new(Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        });
        #[cfg(all(windows, feature = "in-process-decode"))]
        if self.jobs == 1
            && matches!(
                self.capture_backend,
                command::CaptureBackendPolicy::Auto | command::CaptureBackendPolicy::Libav
            )
            && std::env::var_os("GT_SUBPROCESS_ENCODER").is_none()
            && let Err(error) = scheduler.enable_native_drain()
        {
            eprintln!("[serve] Using synchronous encoder cleanup: {error}");
        }
        scheduler
    }

    fn configure_cpu_policy(&self) {
        if matches!(
            self.capture_backend,
            command::CaptureBackendPolicy::Auto | command::CaptureBackendPolicy::Libav
        ) {
            match self.cpu_policy.configure() {
                Ok(Some(cores)) => eprintln!(
                    "[serve] Using {cores} performance logical CPUs; --cpu-policy all keeps OS scheduling"
                ),
                Ok(None) => {}
                Err(error) => eprintln!("[serve] Keeping OS CPU scheduling: {error}"),
            }
        }
    }
}

static DDS_LISTENER: Mutex<Option<Child>> = Mutex::new(None);

pub(crate) fn stop_dds_listener() {
    let mut listener = DDS_LISTENER.lock().unwrap();
    if let Some(mut child) = listener.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn service_log(managed: bool, message: std::fmt::Arguments<'_>) {
    if managed {
        eprintln!("{message}");
    } else {
        println!("{message}");
    }
}

fn ya_command(ya: &Path, _managed: bool) -> ProcessCommand {
    #[cfg(windows)]
    if _managed {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut command = ProcessCommand::new(ya);
        command.creation_flags(CREATE_NO_WINDOW);
        return command;
    }
    ProcessCommand::new(ya)
}

fn subscribe(
    ya: &Path,
    scheduler: &Scheduler,
) -> anyhow::Result<Option<std::process::ChildStdout>> {
    let mut listener = DDS_LISTENER.lock().unwrap();
    let managed = {
        let state = scheduler.state.lock().unwrap();
        if state.stopping() {
            return Ok(None);
        }
        state.control.is_some()
    };
    let mut child = ya_command(ya, managed)
        .args([
            "sub",
            &format!(
                "{REQUEST_EVENT},{CANCEL_EVENT},{PING_EVENT},{}",
                delivery::SUBMIT
            ),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn_piped()
        .with_context(|| {
            format!(
                "Cannot start `ya sub` with {}; is Yazi installed?",
                ya.display()
            )
        })?;
    let stdout = child
        .stdout
        .take()
        .context("Cannot read messages from `ya sub`")?;
    *listener = Some(child);
    drop(listener);
    let mut state = scheduler.state.lock().unwrap();
    if let Some(control) = &mut state.control {
        control.error = None;
    } else {
        println!("[serve] Subscribed to Yazi DDS event {REQUEST_EVENT}");
    }
    Ok(Some(stdout))
}

fn receive_yazi_requests(
    scheduler: &Scheduler,
    ya: &Path,
    replies: Replies,
    mut stdout: std::process::ChildStdout,
) -> anyhow::Result<()> {
    loop {
        read_dds_stream(BufReader::new(stdout), scheduler, &replies);

        stop_dds_listener();
        let managed = {
            let mut state = scheduler.state.lock().unwrap();
            if state.stopping() {
                return Ok(());
            }
            if let Some(control) = &mut state.control {
                control.error = Some("ya sub disconnected, retrying".to_owned());
            }
            state.control.is_some()
        };
        eprintln!("[serve] `ya sub` disconnected; retrying");
        loop {
            if managed {
                thread::park_timeout(Duration::from_secs(1));
            } else {
                thread::sleep(Duration::from_secs(1));
            }
            match subscribe(ya, scheduler) {
                Ok(Some(stream)) => {
                    stdout = stream;
                    break;
                }
                Ok(None) => return Ok(()),
                Err(error) if managed => {
                    scheduler
                        .state
                        .lock()
                        .unwrap()
                        .control
                        .as_mut()
                        .unwrap()
                        .error = Some(format!("{error:#}"));
                }
                Err(error) => return Err(error),
            }
        }
    }
}

fn read_dds_stream(input: impl BufRead, scheduler: &Scheduler, replies: &Replies) {
    let managed = scheduler.state.lock().unwrap().control.is_some();
    for line in input.lines() {
        if managed && scheduler.state.lock().unwrap().stopping() {
            break;
        }
        match line {
            Ok(line) if line.split(',').next() == Some(PING_EVENT) => {
                let response = service_response(&line)
                    .and_then(|(receiver, body)| replies.send(receiver, SERVICE_READY_EVENT, body));
                if let Err(error) = response {
                    eprintln!("[serve] Cannot answer service probe: {error}");
                }
            }
            Ok(line) if line.split(',').next() == Some(delivery::SUBMIT) => {
                if let Err(error) = delivery::receive(&line, scheduler, replies) {
                    eprintln!("[serve] Cannot handle preview delivery: {error}");
                }
            }
            Ok(line) => match submit_dds_message(&line, scheduler) {
                Ok(result) => service_log(
                    managed,
                    format_args!("[serve] DDS request: {}", result.protocol()),
                ),
                Err(error) => eprintln!("[serve] Invalid DDS request: {error}"),
            },
            Err(error) => {
                eprintln!("[serve] Cannot read Yazi DDS: {error}");
                break;
            }
        }
    }
}

fn service_response(line: &str) -> anyhow::Result<(&str, String)> {
    let mut fields = line.splitn(4, ',');
    ensure!(fields.next() == Some(PING_EVENT), "unexpected probe event");
    let _receiver = fields.next().context("missing receiver")?;
    let sender = fields.next().context("missing sender")?;
    ensure!(
        sender.parse::<u64>().is_ok_and(|id| id != 0),
        "probe requires a sender"
    );
    let body: serde_json::Value = serde_json::from_str(fields.next().context("missing body")?)?;
    let token = body
        .get("token")
        .and_then(serde_json::Value::as_u64)
        .context("missing probe token")?;
    Ok((
        sender,
        serde_json::json!({ "token": token, "pid": std::process::id(), "delivery_session": delivery::session() }).to_string(),
    ))
}

#[cfg(test)]
fn submit_request(line: &str, scheduler: &Scheduler) -> Result<SubmitResult, ()> {
    let job = Job::from_json(line).ok_or(())?;
    Ok(scheduler.submit(job))
}

fn submit_dds_message(line: &str, scheduler: &Scheduler) -> anyhow::Result<SubmitResult> {
    let mut fields = line.splitn(4, ',');
    let kind = fields.next().context("missing event kind")?;
    ensure!(
        matches!(kind, REQUEST_EVENT | CANCEL_EVENT),
        "unexpected event kind {kind}"
    );
    let _receiver = fields.next().context("missing receiver")?;
    let sender = fields.next().context("missing sender")?;
    let body = fields.next().context("missing JSON body")?;
    let value: serde_json::Value = serde_json::from_str(body).context("invalid JSON body")?;
    if kind == CANCEL_EVENT {
        ensure!(
            sender != "0" && !sender.is_empty(),
            "cancellation requires a sender"
        );
        let cache = value
            .get("cache")
            .and_then(serde_json::Value::as_str)
            .context("missing cache")?;
        scheduler.cancel_preview(
            sender,
            Path::new(cache),
            value.get("request_id").and_then(serde_json::Value::as_u64),
        );
        return Ok(SubmitResult::Cancelled);
    }
    let mut job = Job::from_value(&value).context("invalid job fields")?;
    if job.yazi_id.is_none() && sender != "0" {
        job.yazi_id = Some(sender.to_owned());
    }
    if value.get("latest").and_then(serde_json::Value::as_bool) == Some(true) {
        // Interactive interest belongs to the DDS sender, not a forwarded
        // notification target. CLI/batch clients retain the legacy behavior.
        ensure!(
            sender != "0" && !sender.is_empty(),
            "latest preview requires a sender"
        );
        job.yazi_id = Some(sender.to_owned());
        Ok(scheduler.submit_inner(job, true))
    } else {
        Ok(scheduler.submit(job))
    }
}

fn worker(
    worker_id: usize,
    scheduler: Arc<Scheduler>,
    capture_backend: command::CaptureBackendPolicy,
    ya: PathBuf,
) {
    let managed = scheduler.state.lock().unwrap().control.is_some();
    let publish = |receiver: &str, event: &str, payload: &str| {
        publish_yazi_event(&ya, receiver, event, payload, managed.then_some(&scheduler))
    };
    while let Some(task) = scheduler.next_task() {
        #[cfg(not(all(windows, feature = "in-process-decode")))]
        let ServiceTask::Process(job) = task;
        #[cfg(all(windows, feature = "in-process-decode"))]
        let job = match task {
            ServiceTask::Process(job) => job,
            ServiceTask::CheckCleanup(waiters) => {
                let (job, result) = waiters.resolve(&scheduler, capture_backend);
                notify_yazi(&job, &result, publish);
                continue;
            }
        };
        let started = Instant::now();
        service_log(
            managed,
            format_args!(
                "[serve:{worker_id}] Processing: {} -> {}",
                job.file_name(),
                job.cache.display()
            ),
        );
        let completion = complete_job(
            &scheduler,
            &job,
            capture_backend,
            |backend, control| {
                vcs_for_job(&job.file, &job.cache, job.media.as_ref(), backend)
                    .run_with_control(control)
            },
            || publish_manifest(&job, capture_backend),
        );
        if std::env::var("GT_PROTO_MI_STATS").is_ok_and(|value| value == "1") {
            report_mi_stats();
        }
        if completion.outcome == ServiceJobOutcome::Reused {
            service_log(
                managed,
                format_args!("[serve:{worker_id}] Cache hit: {}", job.file_name()),
            );
        }
        notify_yazi(&job, &completion, publish);
        match completion.outcome {
            ServiceJobOutcome::Published | ServiceJobOutcome::Reused => {
                service_log(
                    managed,
                    format_args!(
                        "[serve:{worker_id}] Done: {} ({:.1}s)",
                        job.file_name(),
                        started.elapsed().as_secs_f32()
                    ),
                );
            }
            ServiceJobOutcome::Cancelled => {
                service_log(
                    managed,
                    format_args!(
                        "[serve:{worker_id}] Cancelled: {} ({:.3}s)",
                        job.file_name(),
                        started.elapsed().as_secs_f32()
                    ),
                );
            }
            ServiceJobOutcome::Failed(_) => {}
        }
    }
}

struct ServiceCompletion {
    outcome: ServiceJobOutcome,
    subscribers: Vec<String>,
    delivery_numbers: HashMap<String, u64>,
}

#[derive(Debug, Eq, PartialEq)]
enum ServiceJobOutcome {
    Published,
    Reused,
    Cancelled,
    Failed(String),
}

impl ServiceJobOutcome {
    fn delivery_status(&self) -> DeliveryStatus {
        match self {
            Self::Published | Self::Reused => DeliveryStatus::Ready,
            Self::Cancelled => DeliveryStatus::Cancelled,
            Self::Failed(reason) => DeliveryStatus::Failed(reason.as_str().into()),
        }
    }
}

fn complete_job(
    scheduler: &Scheduler,
    job: &Job,
    capture_backend: command::CaptureBackendPolicy,
    run_capture: impl FnOnce(command::CaptureBackendPolicy, &PreviewRun) -> anyhow::Result<()>,
    publish: impl FnOnce() -> anyhow::Result<()>,
) -> ServiceCompletion {
    let control = Arc::clone(&scheduler.state.lock().unwrap().active[&job.cache].run);
    let cached = cache_is_current(job, capture_backend);
    #[cfg(all(windows, feature = "in-process-decode"))]
    let cleanup_error = control
        .native
        .as_ref()
        .and_then(|run| run.failure())
        .filter(|fault| fault.key == job.cache || !cached)
        .map(|fault| fault.to_string());
    #[cfg(not(all(windows, feature = "in-process-decode")))]
    let cleanup_error = None;
    let outcome = if let Some(reason) = cleanup_error {
        eprintln!("[serve] Error: {}: {reason}", job.file_name());
        ServiceJobOutcome::Failed(reason)
    } else if cached {
        ServiceJobOutcome::Reused
    } else {
        match run_capture(capture_backend, &control) {
            Ok(()) => match publish() {
                Ok(()) => ServiceJobOutcome::Published,
                Err(error) => {
                    eprintln!("[serve] Manifest error: {}: {error}", job.file_name());
                    ServiceJobOutcome::Failed(error.to_string())
                }
            },
            Err(_) if control.is_cancelled() => ServiceJobOutcome::Cancelled,
            Err(error) => {
                eprintln!("[serve] Error: {}: {error}", job.file_name());
                ServiceJobOutcome::Failed(error.to_string())
            }
        }
    };
    #[cfg(all(windows, feature = "in-process-decode"))]
    if outcome == ServiceJobOutcome::Cancelled
        && control
            .native
            .as_ref()
            .is_some_and(|run| run.hand_off(&job.cache))
    {
        return ServiceCompletion {
            outcome,
            subscribers: Vec::new(),
            delivery_numbers: HashMap::new(),
        };
    }
    let (subscribers, delivery_numbers) = scheduler.finish_job(&job.cache, &outcome);
    ServiceCompletion {
        outcome,
        subscribers,
        delivery_numbers,
    }
}

fn source_descriptor(metadata: &fs::Metadata) -> anyhow::Result<SourceDescriptor> {
    let modified_s = metadata
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    Ok(SourceDescriptor {
        size: metadata.len(),
        modified_s,
    })
}

fn manifest_path(cache: &Path, source: &SourceDescriptor) -> PathBuf {
    PathBuf::from(format!(
        "{}.{}-{}.json",
        cache.display(),
        source.size,
        source.modified_s
    ))
}

fn current_manifest(
    job: &Job,
    backend: command::CaptureBackendPolicy,
) -> anyhow::Result<(SourceDescriptor, serde_json::Value)> {
    let source_metadata = fs::metadata(&job.file)?;
    ensure!(source_metadata.is_file(), "preview source is not a file");
    let source = source_descriptor(&source_metadata)?;
    ensure!(
        job.source
            .as_ref()
            .is_none_or(|requested| requested == &source),
        "preview source changed since the request"
    );
    let mut output = fs::File::open(&job.cache)?;
    let output_metadata = output.metadata()?;
    ensure!(output_metadata.is_file(), "preview output is not a file");
    let mut header = [0; 12];
    output.read_exact(&mut header)?;
    ensure!(
        &header[4..8] == b"ftyp" && matches!(&header[8..12], b"avif" | b"avis"),
        "preview output has no AVIF header"
    );
    let modified_ns = |metadata: &fs::Metadata| -> anyhow::Result<String> {
        Ok(metadata
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .to_string())
    };
    let manifest = serde_json::json!({
        "source_size": source.size,
        "source_modified_s": source.modified_s,
        "source_modified_ns": modified_ns(&source_metadata)?,
        "source_path": fs::canonicalize(&job.file)?.to_string_lossy(),
        "output_size": output_metadata.len(),
        "output_modified_ns": modified_ns(&output_metadata)?,
        "profile": CACHE_PROFILE,
        "backend_policy": backend.name(),
        "prototype_run": prototype_run(),
    });
    Ok((source, manifest))
}

fn cache_is_current(job: &Job, backend: command::CaptureBackendPolicy) -> bool {
    // Diagnostic knobs can change the capture profile or intentionally omit
    // work. Neither consume cached results nor promote them to normal runs.
    if prototype_run() || job.force_refresh {
        return false;
    }
    let check = || -> anyhow::Result<bool> {
        #[cfg(all(test, windows, feature = "in-process-decode"))]
        {
            let gate = super::native_drain::testing::CACHE_CHECKS
                .lock()
                .unwrap()
                .remove(&job.cache);
            if let Some(gate) = gate {
                gate.wait();
            }
        }
        let (source, expected) = current_manifest(job, backend)?;
        let bytes = fs::read(manifest_path(&job.cache, &source))?;
        let mut stored: serde_json::Value = serde_json::from_slice(&bytes)?;
        let receipts = stored.as_object_mut().and_then(|m| m.remove("refresh_ids"));
        let refreshed = job.refresh_ids.iter().all(|(sender, id)| {
            receipts.as_ref().and_then(|saved| saved[sender].as_u64()) == Some(*id)
        });
        Ok(stored == expected && refreshed)
    };
    // Missing, legacy, changed or invalid artifacts take the generation path.
    check().unwrap_or(false)
}

fn prototype_run() -> bool {
    std::env::vars_os().any(|(name, _)| name.to_string_lossy().starts_with("GT_PROTO_"))
}

fn publish_manifest(job: &Job, backend: command::CaptureBackendPolicy) -> anyhow::Result<()> {
    let (source, mut manifest) = current_manifest(job, backend)?;
    if !job.refresh_ids.is_empty() {
        manifest["refresh_ids"] = serde_json::json!(job.refresh_ids);
    }
    let manifest_path = manifest_path(&job.cache, &source);
    let parent = manifest_path.parent().unwrap_or_else(|| Path::new("."));
    let temporary = parent.join(format!(".{}.tmp", fastrand::u64(..)));
    fs::write(&temporary, manifest.to_string())?;
    if let Err(error) = fs::rename(&temporary, &manifest_path) {
        if manifest_path.exists() {
            fs::remove_file(&manifest_path)?;
            fs::rename(&temporary, &manifest_path)?;
        } else {
            return Err(error.into());
        }
    }
    Ok(())
}

fn notify_yazi(
    job: &Job,
    completion: &ServiceCompletion,
    mut publish: impl FnMut(&str, &str, &str) -> anyhow::Result<()>,
) {
    let (event, failure_reason) = match &completion.outcome {
        ServiceJobOutcome::Published | ServiceJobOutcome::Reused => (READY_EVENT, None),
        ServiceJobOutcome::Failed(reason) => (FAILED_EVENT, Some(reason)),
        ServiceJobOutcome::Cancelled => return,
    };
    let mut payload = serde_json::json!({
        "file": job.file.to_string_lossy(),
        "cache": job.cache.to_string_lossy(),
    });
    if let Some(reason) = failure_reason {
        payload["error"] = reason.as_str().into();
    }
    for yazi_id in &completion.subscribers {
        let mut payload = payload.clone();
        if let Some(number) = completion.delivery_numbers.get(yazi_id) {
            payload["request_id"] = (*number).into();
            payload["session"] = delivery::session().into();
        }
        let payload = payload.to_string();
        if let Err(error) = publish(yazi_id, event, &payload) {
            eprintln!("[serve] Cannot notify Yazi: {error}");
        }
    }
}

fn publish_yazi_event(
    ya: &Path,
    receiver: &str,
    event: &str,
    payload: &str,
    managed: Option<&Scheduler>,
) -> anyhow::Result<()> {
    let mut command = ya_command(ya, managed.is_some());
    command.args(["pub-to", receiver, event, "--json", payload]);
    let status = if let Some(scheduler) = managed {
        if scheduler.state.lock().unwrap().stopping() {
            return Ok(());
        }
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn_piped()
            .context("Cannot publish through `ya`")?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error.into());
                }
            }
            if scheduler.state.lock().unwrap().stopping() || Instant::now() >= deadline {
                let _ = child.kill();
                child.wait()?;
                anyhow::bail!("Stopped `ya pub-to`");
            }
            thread::sleep(Duration::from_millis(10));
        }
    } else {
        command.status().context("Cannot publish through `ya`")?
    };
    ensure!(status.success(), "Yazi notification exited with {status}");
    Ok(())
}

impl Send {
    pub fn run(self) -> anyhow::Result<()> {
        let request = serde_json::json!({
            "file": self.file.to_string_lossy(),
            "cache": self.cache.to_string_lossy(),
            "yazi_id": self.yazi_id,
            "source_size": self.source_size,
            "source_modified_s": self.source_modified_s,
            "duration_s": self.duration_s,
            "width": self.width,
            "height": self.height,
            "codec": self.codec,
            "source_time_base_numerator": self.source_time_base_numerator,
            "source_time_base_denominator": self.source_time_base_denominator,
        })
        .to_string();
        let status = ProcessCommand::new("ya")
            .args(["pub-to", "0", REQUEST_EVENT, "--json", &request])
            .status()
            .context("Cannot publish the request through `ya`")?;
        ensure!(status.success(), "`ya pub-to` exited with {status}");
        Ok(())
    }
}

#[cfg(test)]
fn run_vcs(
    video: &Path,
    output: &Path,
    media: Option<&command::MediaDescriptor>,
    capture_backend: command::CaptureBackendPolicy,
) -> anyhow::Result<()> {
    ensure!(video.exists(), "Video file not found: {}", video.display());
    vcs_for_job(video, output, media, capture_backend).run()
}

/// Prototype bisection: force mimalloc to release idle pages, then report the
/// process RSS/commit. If commit drops after mi_collect, retention is allocator
/// idle-page caching; if it stays, blocks are genuinely leaked.
#[cfg(feature = "proto-mimalloc")]
fn report_mi_stats() {
    unsafe extern "C" {
        fn mi_collect(force: i32);
        fn mi_process_info(
            elapsed_msecs: *mut usize,
            user_msecs: *mut usize,
            system_msecs: *mut usize,
            current_rss: *mut usize,
            peak_rss: *mut usize,
            current_commit: *mut usize,
            peak_commit: *mut usize,
            page_faults: *mut usize,
        );
    }
    unsafe {
        mi_collect(1);
        let (mut rss, mut peak, mut commit) = (0usize, 0usize, 0usize);
        mi_process_info(
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut rss,
            &mut peak,
            &mut commit,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        eprintln!(
            "[proto] mi_collect: rss={}MB peak={}MB commit={}MB",
            rss / 1048576,
            peak / 1048576,
            commit / 1048576
        );
    }
}

#[cfg(not(feature = "proto-mimalloc"))]
fn report_mi_stats() {}

fn vcs_for_job(
    video: &Path,
    output: &Path,
    media: Option<&command::MediaDescriptor>,
    capture_backend: command::CaptureBackendPolicy,
) -> command::Vcs {
    command::Vcs {
        columns: 3,
        output: Some(output.to_path_buf()),
        avif_crf: 30,
        avif_codec: "libsvtav1".to_string(),
        avif_preset: None,
        avif_fps: 20.0,
        capture_width: None,
        capture_height: Some(160),
        args: command::Extract {
            local_only: false,
            number: std::env::var("GT_PROTO_CAPTURES")
                .ok()
                .and_then(|value| value.parse::<u32>().ok())
                .unwrap_or(9),
            ignore_start: std::env::var("GT_PROTO_IGNORE_START")
                .ok()
                .and_then(|value| value.parse::<f32>().ok())
                .map(command::DurationOrPercent::Seconds)
                .unwrap_or_default(),
            ignore_end: Default::default(),
            capture_frames: None,
            capture_time: command::HumanDuration { seconds: 1.5 },
            vfilter: None,
            threads: 4,
            output_dir: None,
            video: video.to_path_buf(),
            media: media.cloned(),
        },
        keep: false,
        webp: 0,
        profile: false,
        capture_backend,
        authority_manifest: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::cell::Cell;
    #[cfg(all(target_os = "macos", feature = "in-process-decode"))]
    use std::cell::RefCell;
    use std::io::Write;

    fn job(cache: &str) -> Job {
        Job {
            file: PathBuf::from("video.mkv"),
            cache: PathBuf::from(cache),
            source: None,
            media: None,
            yazi_id: None,
            force_refresh: false,
            refresh_ids: HashMap::new(),
        }
    }

    #[test]
    fn coalesces_requests_for_the_same_preview_cache() {
        let scheduler = Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        };

        assert_eq!(scheduler.submit(job("preview.avif")), SubmitResult::Queued);
        assert_eq!(scheduler.submit(job("preview.avif")), SubmitResult::Shared);
        assert_eq!(scheduler.next().cache, PathBuf::from("preview.avif"));
    }

    #[test]
    fn service_probe_replies_to_the_dds_sender_with_the_same_token() {
        let (receiver, body) =
            service_response("vimg-gridthumb-ping,0,123,{\"token\":7,\"yazi_id\":\"456\"}")
                .unwrap();
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(receiver, "123");
        assert_eq!(body["token"], 7);
        assert_eq!(body["pid"], std::process::id());
        for invalid in [
            "vimg-gridthumb-ping,0,0,{\"token\":7}",
            "vimg-gridthumb-ping,0,123,{}",
            "vimg-gridthumb-ping,0,123,{\"token\":\"7\"}",
            "vimg-gridthumb-ping,0,123,invalid",
            "vimg-gridthumb-request,0,123,{\"token\":7}",
        ] {
            assert!(service_response(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn latest_preview_drops_only_orphaned_queued_jobs() {
        let scheduler = Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        };
        let send = |cache: &str, sender: &str, latest: bool| {
            submit_dds_message(
                &format!(
                    "{REQUEST_EVENT},0,{sender},{}",
                    serde_json::json!({"file":"video.mkv","cache":cache,"latest":latest})
                ),
                &scheduler,
            )
            .unwrap()
        };
        send("active.avif", "1", true);
        scheduler.next();
        send("shared.avif", "1", true);
        send("shared.avif", "2", true);
        send("orphan.avif", "1", true);
        send("batch.avif", "1", false);
        send("selected.avif", "1", true);
        let state = scheduler.state.lock().unwrap();
        assert!(
            !state
                .admission_order
                .contains(&PathBuf::from("orphan.avif"))
        );
        assert!(
            state
                .admission_order
                .contains(&PathBuf::from("active.avif"))
        );
        assert!(
            state
                .admission_order
                .contains(&PathBuf::from("shared.avif"))
        );
        assert!(state.admission_order.contains(&PathBuf::from("batch.avif")));
        assert_eq!(state.admission_order.len(), 4);
        drop(state);
        assert!(scheduler.finish(Path::new("active.avif")).is_empty());
        assert_eq!(scheduler.next().cache, Path::new("selected.avif"));
        assert_eq!(scheduler.finish(Path::new("selected.avif")), ["1"]);
        assert_eq!(scheduler.next().cache, Path::new("batch.avif"));
        assert_eq!(scheduler.finish(Path::new("batch.avif")), ["1"]);
        assert_eq!(scheduler.next().cache, Path::new("shared.avif"));
        assert_eq!(scheduler.finish(Path::new("shared.avif")), ["2"]);
    }

    #[test]
    fn cancelled_writer_releases_cache_before_reselected_job_starts() {
        let scheduler = Scheduler {
            state: Mutex::default(),
            ready: Condvar::new(),
        };
        let mut request = job("shared.avif");
        for id in ["1", "2"] {
            request.yazi_id = Some(id.into());
            scheduler.submit_inner(request.clone(), true);
        }
        let active = scheduler.next();
        let result = complete_job(
            &scheduler,
            &active,
            command::CaptureBackendPolicy::Auto,
            |_, run| {
                scheduler.cancel_preview("1", &active.cache, None);
                assert!(!run.is_cancelled(), "second instance is still waiting");
                scheduler.cancel_preview("2", &active.cache, None);
                assert!(run.is_cancelled());
                request.force_refresh = true;
                scheduler.submit_inner(request.clone(), true);
                request.force_refresh = false;
                scheduler.submit_inner(request.clone(), true);
                assert!(run.is_cancelled());
                assert!(scheduler.state.lock().unwrap().queued.is_empty());
                anyhow::bail!("interrupted at frame boundary")
            },
            || panic!("cancelled job must not publish a manifest"),
        );
        assert_eq!(result.outcome, ServiceJobOutcome::Cancelled);
        assert!(result.subscribers.is_empty());
        let fresh = scheduler.next();
        assert!(fresh.is_refresh());
        let result = complete_job(
            &scheduler,
            &fresh,
            command::CaptureBackendPolicy::Auto,
            |_, run| {
                assert!(!run.is_cancelled());
                Ok(())
            },
            || Ok(()),
        );
        assert_eq!(result.subscribers, ["2"]);
        assert_eq!(result.outcome, ServiceJobOutcome::Published);
    }

    #[test]
    fn active_batch_survives_the_last_preview_leaving() {
        for subscriber in [None, Some("batch".to_owned())] {
            let scheduler = Scheduler {
                state: Mutex::default(),
                ready: Condvar::new(),
            };
            let mut request = job("shared.avif");
            request.yazi_id = Some("interactive".into());
            scheduler.submit_inner(request.clone(), true);
            let active = scheduler.next();
            request.yazi_id = subscriber.clone();
            scheduler.submit(request);
            scheduler.cancel_preview("interactive", &active.cache, None);
            let result = complete_job(
                &scheduler,
                &active,
                command::CaptureBackendPolicy::Auto,
                |_, run| {
                    assert!(!run.is_cancelled());
                    Ok(())
                },
                || Ok(()),
            );
            assert_eq!(result.outcome, ServiceJobOutcome::Published);
            assert_eq!(
                result.subscribers,
                subscriber.into_iter().collect::<Vec<_>>()
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn only_the_last_withdrawal_interrupts_a_waiting_encoder() {
        for remaining in [None, Some("batch"), Some("2")] {
            let scheduler = Scheduler {
                state: Mutex::default(),
                ready: Condvar::new(),
            };
            let mut request = job("waiting-encoder.avif");
            for sender in ["1", "2"] {
                request.yazi_id = Some(sender.into());
                scheduler.submit_inner(request.clone(), true);
            }
            let active = scheduler.next();
            if remaining == Some("batch") {
                request.yazi_id = Some("batch".into());
                scheduler.submit(request);
            }
            let result = complete_job(
                &scheduler,
                &active,
                command::CaptureBackendPolicy::Auto,
                |_, run| {
                    run.with_waiting_encoder(|| {
                        scheduler.cancel_preview("1", &active.cache, None);
                        assert!(!run.is_cancelled());
                        if remaining != Some("2") {
                            scheduler.cancel_preview("2", &active.cache, None);
                        }
                    })
                },
                || {
                    assert!(remaining.is_some(), "cancelled encoder must not publish");
                    Ok(())
                },
            );
            if let Some(subscriber) = remaining {
                assert_eq!(result.outcome, ServiceJobOutcome::Published);
                assert_eq!(result.subscribers, [subscriber]);
            } else {
                assert_eq!(result.outcome, ServiceJobOutcome::Cancelled);
                assert!(result.subscribers.is_empty());
            }
        }
    }

    #[test]
    fn cancel_preview_is_scoped_to_sender_and_cache() {
        let scheduler = Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        };
        for sender in ["1", "2"] {
            submit_dds_message(
                &format!(
                    "{REQUEST_EVENT},0,{sender},{}",
                    serde_json::json!({"file":"video.mkv","cache":"shared.avif","latest":true})
                ),
                &scheduler,
            )
            .unwrap();
        }
        let cancel = |sender: &str, cache: &str| {
            submit_dds_message(
                &format!(
                    "vimg-gridthumb-cancel,0,{sender},{}",
                    serde_json::json!({"cache":cache})
                ),
                &scheduler,
            )
            .unwrap();
        };
        cancel("1", "old.avif");
        cancel("2", "shared.avif");
        assert!(
            scheduler
                .state
                .lock()
                .unwrap()
                .admission_order
                .contains(&PathBuf::from("shared.avif"))
        );
        cancel("1", "shared.avif");
        let state = scheduler.state.lock().unwrap();
        assert!(state.admission_order.is_empty());
        assert!(state.queued.is_empty());
    }

    #[test]
    fn coalesced_capture_job_completes_for_every_waiting_yazi_subscriber() {
        let scheduler = Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        };
        let mut first = job("preview.avif");
        first.yazi_id = Some("first".to_owned());
        let mut second = job("preview.avif");
        second.yazi_id = Some("second".to_owned());

        assert_eq!(scheduler.submit(first), SubmitResult::Queued);
        assert_eq!(scheduler.submit(second), SubmitResult::Shared);
        let active = scheduler.next();
        let mut subscribers = scheduler.finish(&active.cache);
        subscribers.sort();

        assert_eq!(subscribers, ["first", "second"]);
    }

    #[test]
    fn service_execution_seam_uses_the_startup_policy_for_explicit_and_auto_jobs() {
        for policy in [
            command::CaptureBackendPolicy::Ffmpeg,
            command::CaptureBackendPolicy::Auto,
            command::CaptureBackendPolicy::Libav,
            command::CaptureBackendPolicy::VideoToolbox,
        ] {
            let scheduler = Scheduler {
                state: Mutex::new(QueueState::default()),
                ready: Condvar::new(),
            };
            assert_eq!(scheduler.submit(job("preview.avif")), SubmitResult::Queued);
            let active = scheduler.next();
            let applied_policy = Cell::new(None);

            let completion = complete_job(
                &scheduler,
                &active,
                policy,
                |backend, _| {
                    applied_policy.set(Some(backend));
                    Ok(())
                },
                || Ok(()),
            );

            assert_eq!(completion.outcome, ServiceJobOutcome::Published);
            assert_eq!(applied_policy.get(), Some(policy));
        }
    }

    #[cfg(all(target_os = "macos", feature = "in-process-decode"))]
    #[test]
    fn service_auto_publishes_the_ffmpeg_result_after_both_in_process_attempts_fail() {
        let scheduler = Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        };
        assert_eq!(scheduler.submit(job("preview.avif")), SubmitResult::Queued);
        let active = scheduler.next();
        let mut vcs = command::Vcs::try_parse_from([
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
        let capture =
            command::Capture::plan(&vcs.args, vcs.capture_height, vcs.capture_width, false)
                .unwrap();
        let started = RefCell::new(Vec::new());
        let published = Cell::new(false);

        let completion = complete_job(
            &scheduler,
            &active,
            command::CaptureBackendPolicy::Auto,
            |policy, _| {
                assert_eq!(policy, command::CaptureBackendPolicy::Auto);
                let _selected = crate::command::vcs::execute_vcs_backend_candidates(
                    &vcs,
                    &capture,
                    |backend| {
                        started.borrow_mut().push(backend);
                        match backend {
                            command::CaptureBackendPolicy::VideoToolbox
                            | command::CaptureBackendPolicy::Libav => {
                                Err(command::CaptureBackendFailure::attempt(
                                    backend,
                                    "decode",
                                    anyhow::anyhow!("injected backend failure"),
                                )
                                .into())
                            }
                            command::CaptureBackendPolicy::Ffmpeg => Ok(()),
                            command::CaptureBackendPolicy::Auto => unreachable!(),
                        }
                    },
                )?;
                Ok(())
            },
            || {
                published.set(true);
                Ok(())
            },
        );

        assert_eq!(completion.outcome, ServiceJobOutcome::Published);
        assert!(published.get());
        assert_eq!(
            started.into_inner(),
            [
                command::CaptureBackendPolicy::VideoToolbox,
                command::CaptureBackendPolicy::Libav,
                command::CaptureBackendPolicy::Ffmpeg,
            ]
        );
    }

    #[test]
    fn fatal_service_capture_error_skips_publication_and_releases_the_next_job() {
        let scheduler = Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        };
        let mut active_job = job("active.avif");
        active_job.yazi_id = Some("waiting".to_owned());
        assert_eq!(scheduler.submit(active_job), SubmitResult::Queued);
        let active = scheduler.next();
        assert_eq!(scheduler.submit(job("next.avif")), SubmitResult::Queued);
        let published = Cell::new(false);

        let completion = complete_job(
            &scheduler,
            &active,
            command::CaptureBackendPolicy::Auto,
            |_, _| anyhow::bail!("injected fatal capture error"),
            || {
                published.set(true);
                Ok(())
            },
        );

        assert_eq!(
            completion.outcome,
            ServiceJobOutcome::Failed("injected fatal capture error".to_owned())
        );
        assert_eq!(completion.subscribers, ["waiting"]);
        assert!(!published.get());
        assert_eq!(scheduler.next().cache, PathBuf::from("next.avif"));
    }

    #[test]
    fn replaces_the_oldest_unstarted_preview_at_capacity() {
        let scheduler = Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        };
        assert_eq!(scheduler.submit(job("active.avif")), SubmitResult::Queued);
        assert_eq!(scheduler.next().cache, PathBuf::from("active.avif"));
        for index in 0..MAX_JOBS - 1 {
            assert_eq!(
                scheduler.submit(job(&format!("{index}.avif"))),
                SubmitResult::Queued
            );
        }
        assert_eq!(scheduler.submit(job("newest.avif")), SubmitResult::Queued);
        let state = scheduler.state.lock().unwrap();
        assert!(!state.admission_order.contains(&PathBuf::from("0.avif")));
        assert_eq!(state.admission_order.len(), MAX_JOBS);
        assert_eq!(state.queued.len(), MAX_JOBS - 1);
        assert_eq!(state.active.len(), 1);
        assert!(
            state
                .admission_order
                .contains(&PathBuf::from("active.avif"))
        );
        drop(state);
        scheduler.finish(Path::new("active.avif"));
        assert_eq!(scheduler.next().cache, PathBuf::from("newest.avif"));
    }

    #[test]
    fn never_runs_more_than_ten_jobs_at_once() {
        let scheduler = Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        };
        for index in 0..MAX_JOBS {
            assert_eq!(
                scheduler.submit(job(&format!("{index}.avif"))),
                SubmitResult::Queued
            );
            scheduler.next();
        }

        let state = scheduler.state.lock().unwrap();
        assert_eq!(state.active.len(), MAX_JOBS);
        drop(state);
        assert_eq!(scheduler.submit(job("overflow.avif")), SubmitResult::Busy);
    }

    #[test]
    fn dds_request_uses_sender_as_the_yazi_subscriber() {
        let scheduler = Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        };
        let line = concat!(
            "vimg-gridthumb-request,0,987654321,",
            r#"{"file":"video,one.mkv","cache":"preview.avif"}"#
        );

        assert_eq!(
            submit_dds_message(line, &scheduler).unwrap(),
            SubmitResult::Queued
        );
        let active = scheduler.next();
        assert_eq!(active.file, PathBuf::from("video,one.mkv"));
        assert_eq!(scheduler.finish(&active.cache), ["987654321"]);
    }

    #[test]
    fn explicit_yazi_id_takes_precedence_over_a_cli_dds_sender() {
        let scheduler = Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        };
        let line = concat!(
            "vimg-gridthumb-request,0,111,",
            r#"{"file":"video.mkv","cache":"preview.avif","yazi_id":"222"}"#
        );

        assert_eq!(
            submit_dds_message(line, &scheduler).unwrap(),
            SubmitResult::Queued
        );
        let active = scheduler.next();
        assert_eq!(scheduler.finish(&active.cache), ["222"]);
    }

    #[test]
    fn manifest_path_is_bound_to_the_source_identity() {
        let path = manifest_path(
            Path::new("preview.avif"),
            &SourceDescriptor {
                size: 42,
                modified_s: 7,
            },
        );
        assert_eq!(path, PathBuf::from("preview.avif.42-7.json"));
    }

    #[test]
    fn accepts_an_optional_source_descriptor_from_the_protocol() {
        let job = Job::from_json(
            r#"{"file":"video.mkv","cache":"preview.avif","source_size":42,"source_modified_s":7}"#,
        )
        .unwrap();
        assert_eq!(
            job.source,
            Some(SourceDescriptor {
                size: 42,
                modified_s: 7,
            })
        );
    }

    #[test]
    fn accepts_duration_and_dimensions_from_the_media_descriptor() {
        let job = Job::from_json(
            r#"{"file":"video.mkv","cache":"preview.avif","duration_s":12.5,"width":1920,"height":1080,"source_time_base_numerator":1,"source_time_base_denominator":1000}"#,
        )
        .unwrap();
        let media = job.media.unwrap();
        assert_eq!(media.duration_s, Some(12.5));
        assert_eq!(media.width, Some(1920));
        assert_eq!(media.height, Some(1080));
        assert_eq!(
            media.source_time_base,
            Some(command::frame_schedule::Rational::new(1, 1_000))
        );
    }

    #[test]
    fn complete_dds_descriptor_plans_without_reopening_the_video() {
        let job = Job::from_json(
            r#"{"file":"missing-probe-test.mkv","cache":"preview.avif","duration_s":12.5,"width":1920,"height":1080,"codec":"h264","source_time_base_numerator":1,"source_time_base_denominator":1000}"#,
        ).unwrap();
        let vcs = vcs_for_job(
            &job.file,
            &job.cache,
            job.media.as_ref(),
            command::CaptureBackendPolicy::Auto,
        );
        let capture = command::Capture::plan(&vcs.args, Some(160), None, false).unwrap();
        assert_eq!(capture.capture_plan().media().codec, "h264");
        let mut partial = vcs.args;
        partial.media.as_mut().unwrap().codec = None;
        assert!(command::Capture::plan(&partial, Some(160), None, false).is_err());
    }

    pub(super) fn cached_test_job(root: &Path) -> Job {
        let mut job = job("unused");
        job.file = root.join("video.mkv");
        job.cache = root.join("preview.avif");
        fs::write(&job.file, b"source").unwrap();
        // A header fixture for testing manifest reuse, not decoding.
        fs::write(&job.cache, b"\0\0\0\x18ftypavif\0\0\0\0avifmif1").unwrap();
        job
    }

    #[test]
    fn a_published_refresh_survives_service_restart_only_for_its_original_sender_and_id() {
        let root = temporary_test_dir("refresh-receipt");
        let mut job = cached_test_job(&root);
        let policy = command::CaptureBackendPolicy::Auto;
        job.refresh_ids = HashMap::from([("first".into(), 7), ("second".into(), 9)]);
        publish_manifest(&job, policy).unwrap();
        job.refresh_ids = HashMap::from([("first".into(), 7)]);
        assert!(cache_is_current(&job, policy));
        job.refresh_ids = HashMap::from([("second".into(), 9)]);
        assert!(cache_is_current(&job, policy));
        job.refresh_ids = HashMap::from([("other".into(), 7)]);
        assert!(!cache_is_current(&job, policy));
        job.refresh_ids = HashMap::from([("first".into(), 8)]);
        assert!(!cache_is_current(&job, policy));
        job.refresh_ids.clear();
        assert!(cache_is_current(&job, policy));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn completed_cache_skips_generation_and_notifies_all_waiters() {
        let root = temporary_test_dir("cache-hit");
        let mut job = cached_test_job(&root);
        let policy = command::CaptureBackendPolicy::Auto;
        publish_manifest(&job, policy).unwrap();
        let scheduler = Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        };
        job.yazi_id = Some("first".to_owned());
        scheduler.submit(job.clone());
        job.yazi_id = Some("second".to_owned());
        scheduler.submit(job);
        let active = scheduler.next();
        let mut completion = complete_job(
            &scheduler,
            &active,
            policy,
            |_, _| panic!("cache hit must not run capture"),
            || panic!("cache hit must not republish"),
        );
        assert_eq!(completion.outcome, ServiceJobOutcome::Reused);
        completion.subscribers.sort();
        assert_eq!(completion.subscribers, ["first", "second"]);
        assert!(scheduler.state.lock().unwrap().admission_order.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn refreshing_a_queued_cache_bypasses_reuse() {
        let root = temporary_test_dir("cache-refresh");
        let mut job = cached_test_job(&root);
        let policy = command::CaptureBackendPolicy::Auto;
        publish_manifest(&job, policy).unwrap();
        let scheduler = Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        };
        scheduler.submit(job.clone());
        job.force_refresh = true;
        assert_eq!(scheduler.submit(job), SubmitResult::Shared);
        let active = scheduler.next();
        assert!(active.is_refresh());
        let captured = Cell::new(false);
        let completion = complete_job(
            &scheduler,
            &active,
            policy,
            |_, _| {
                captured.set(true);
                Ok(())
            },
            || Ok(()),
        );
        assert!(
            captured.get(),
            "refresh must render even with a valid cache"
        );
        assert_eq!(completion.outcome, ServiceJobOutcome::Published);
        assert!(scheduler.state.lock().unwrap().admission_order.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn batch_refresh_successor_uses_its_request_position_when_the_active_job_finishes() {
        let scheduler = Scheduler {
            state: Mutex::default(),
            ready: Condvar::new(),
        };
        let mut refresh = job("active.avif");
        scheduler.submit(refresh.clone());
        let active = scheduler.next();
        scheduler.submit(job("before.avif"));
        refresh.force_refresh = true;
        scheduler.submit(refresh);
        scheduler.submit(job("after.avif"));
        scheduler.finish(&active.cache);
        for expected in ["after.avif", "active.avif", "before.avif"] {
            let next = scheduler.next();
            assert_eq!(next.cache, Path::new(expected));
            assert_eq!(next.is_refresh(), expected == "active.avif");
            scheduler.finish(&next.cache);
        }
    }

    #[test]
    fn active_refreshes_coalesce_and_notify_only_after_the_fresh_capture() {
        let scheduler = Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        };
        let send = |refresh| {
            submit_dds_message(
                &format!(
                    "{REQUEST_EVENT},0,123,{}",
                    serde_json::json!({
                        "file": "video.mkv", "cache": "preview.avif", "latest": true,
                        "refresh": refresh,
                    })
                ),
                &scheduler,
            )
            .unwrap()
        };
        assert_eq!(send(false), SubmitResult::Queued);
        let active = scheduler.next();
        for _ in 0..3 {
            assert_eq!(send(true), SubmitResult::Shared);
        }
        assert!(scheduler.finish(&active.cache).is_empty());
        {
            let state = scheduler.state.lock().unwrap();
            assert_eq!(state.admission_order.len(), 1);
            assert_eq!(state.queued.len(), 1);
            assert!(state.reruns.is_empty());
        }
        let fresh = scheduler.next();
        assert!(fresh.is_refresh());
        assert_eq!(scheduler.finish(&fresh.cache), ["123"]);
        assert!(scheduler.state.lock().unwrap().admission_order.is_empty());
    }

    #[test]
    fn abandoned_active_refresh_does_not_queue_an_orphan() {
        let scheduler = Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        };
        let mut job = job("preview.avif");
        job.yazi_id = Some("123".into());
        scheduler.submit_inner(job.clone(), true);
        let active = scheduler.next();
        job.force_refresh = true;
        scheduler.submit_inner(job, true);
        scheduler.cancel_preview("123", &active.cache, None);
        assert!(scheduler.finish(&active.cache).is_empty());
        let state = scheduler.state.lock().unwrap();
        assert!(state.admission_order.is_empty());
        assert!(state.queued.is_empty());
        assert!(state.reruns.is_empty());
    }

    #[test]
    fn cache_requires_matching_profile_source_and_unchanged_output() {
        let root = temporary_test_dir("cache-invalid");
        let job = cached_test_job(&root);
        let policy = command::CaptureBackendPolicy::Auto;
        let (source, _) = current_manifest(&job, policy).unwrap();
        let manifest = manifest_path(&job.cache, &source);
        assert!(!cache_is_current(&job, policy));
        fs::write(&manifest, b"{\"source_size\":6,\"source_modified_s\":0}").unwrap();
        assert!(!cache_is_current(&job, policy));
        publish_manifest(&job, policy).unwrap();
        assert!(cache_is_current(&job, policy));
        assert!(!cache_is_current(
            &job,
            command::CaptureBackendPolicy::Ffmpeg
        ));
        let mut stored: serde_json::Value =
            serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        stored["profile"] = "obsolete".into();
        fs::write(&manifest, stored.to_string()).unwrap();
        assert!(!cache_is_current(&job, policy));
        publish_manifest(&job, policy).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&job.cache)
            .unwrap()
            .write_all(b"changed")
            .unwrap();
        assert!(!cache_is_current(&job, policy));
        publish_manifest(&job, policy).unwrap();
        fs::write(&job.cache, b"damaged output").unwrap();
        assert!(!cache_is_current(&job, policy));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cache_rejects_source_changes_within_the_same_second() {
        let root = temporary_test_dir("cache-source-stamp");
        let job = cached_test_job(&root);
        let source = fs::OpenOptions::new().write(true).open(&job.file).unwrap();
        let timestamp = std::time::UNIX_EPOCH + Duration::new(1_700_000_000, 100_000);
        source
            .set_times(fs::FileTimes::new().set_modified(timestamp))
            .unwrap();
        let policy = command::CaptureBackendPolicy::Auto;
        publish_manifest(&job, policy).unwrap();
        assert!(cache_is_current(&job, policy));
        source
            .set_times(fs::FileTimes::new().set_modified(timestamp + Duration::from_millis(1)))
            .unwrap();
        assert!(!cache_is_current(&job, policy));
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn service_startup_policy_is_propagated_to_each_vcs_job() {
        let vcs = vcs_for_job(
            Path::new("video.mkv"),
            Path::new("preview.avif"),
            None,
            command::CaptureBackendPolicy::Auto,
        );

        assert_eq!(vcs.capture_backend, command::CaptureBackendPolicy::Auto);
    }

    #[test]
    fn service_accepts_the_same_named_backend_policy_values_as_vcs() {
        let serve =
            Serve::try_parse_from(["gridthumb", "--capture-backend", "videotoolbox"]).unwrap();

        assert_eq!(
            serve.capture_backend,
            command::CaptureBackendPolicy::VideoToolbox
        );
    }

    #[test]
    fn request_backend_field_does_not_change_service_policy_or_cache_identity() {
        let job = Job::from_json(
            r#"{"file":"video.mkv","cache":"preview.avif","capture_backend":"libav"}"#,
        )
        .unwrap();
        let scheduler = Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        };

        assert_eq!(scheduler.submit(job.clone()), SubmitResult::Queued);
        assert_eq!(scheduler.submit(job), SubmitResult::Shared);
    }

    #[test]
    fn service_request_seam_remains_backend_agnostic() {
        let scheduler = Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        };
        let request = r#"{"file":"video.mkv","cache":"preview.avif","capture_backend":"libav"}"#;

        assert_eq!(
            submit_request(request, &scheduler).unwrap(),
            SubmitResult::Queued
        );
        assert_eq!(
            submit_request(request, &scheduler).unwrap(),
            SubmitResult::Shared
        );
    }

    #[test]
    fn service_fatal_preflight_error_does_not_create_an_output() {
        let root = temporary_test_dir("fatal-service-policy");
        let output = root.join("preview.avif");
        let error = run_vcs(
            &root.join("missing.mkv"),
            &output,
            None,
            command::CaptureBackendPolicy::Auto,
        )
        .unwrap_err();

        assert!(error.to_string().starts_with("Video file not found:"));
        assert!(!output.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(feature = "in-process-decode")]
    fn configure_benchmark_cpu_policy() -> Serve {
        let cpu_policy = std::env::var("GT_BENCH_CPU_POLICY").unwrap_or_else(|_| "auto".into());
        let mut args = vec![
            "serve",
            "--capture-backend",
            "libav",
            "--cpu-policy",
            &cpu_policy,
        ];
        let jobs = std::env::var("GT_BENCH_BATCH_WORKERS").ok();
        if let Some(jobs) = &jobs {
            args.extend(["--jobs", jobs]);
        }
        let service = <Serve as clap::Parser>::try_parse_from(args).unwrap();
        service.configure_cpu_policy();
        service
    }

    #[test]
    fn service_defaults_to_one_worker_and_bounds_explicit_concurrency() {
        let default = <Serve as clap::Parser>::try_parse_from(["serve"]).unwrap();
        assert_eq!(default.jobs, 1);
        assert_eq!(default.ya, PathBuf::from("ya"));
        let configured =
            <Serve as clap::Parser>::try_parse_from(["serve", "--ya", "D:/Yazi tools/ya.exe"])
                .unwrap();
        assert_eq!(configured.ya, PathBuf::from("D:/Yazi tools/ya.exe"));
        for jobs in 1..=MAX_JOBS {
            let value = jobs.to_string();
            for flag in ["--jobs", "-j"] {
                let service =
                    <Serve as clap::Parser>::try_parse_from(["serve", flag, &value]).unwrap();
                assert_eq!(usize::from(service.jobs), jobs);
            }
        }
        for invalid in ["0", "11", "-1", "256", "1.5", "invalid"] {
            assert!(<Serve as clap::Parser>::try_parse_from(["serve", "--jobs", invalid]).is_err());
        }
    }

    #[test]
    fn service_cpu_policy_defaults_to_auto_and_accepts_all() {
        let default = <Serve as clap::Parser>::try_parse_from(["serve"]).unwrap();
        assert_eq!(default.cpu_policy, command::ServiceCpuPolicy::Auto);
        let all =
            <Serve as clap::Parser>::try_parse_from(["serve", "--cpu-policy", "all"]).unwrap();
        assert_eq!(all.cpu_policy, command::ServiceCpuPolicy::All);
        assert!(
            <Serve as clap::Parser>::try_parse_from(["serve", "--cpu-policy", "invalid"]).is_err()
        );
    }

    #[cfg(feature = "in-process-decode")]
    #[test]
    #[ignore = "measures concurrent native service renders; requires sample/input.mkv"]
    fn parallel_service_renders() {
        configure_benchmark_cpu_policy();
        let video = PathBuf::from("sample/input.mkv");
        let root = temporary_test_dir("service-parallel-benchmark");
        let count = std::env::var("GT_BENCH_PARALLEL_JOBS")
            .ok()
            .map(|value| value.parse::<usize>().unwrap())
            .unwrap_or(4);
        assert!((1..=MAX_JOBS).contains(&count));
        // Match an idle resident service before submitting the whole batch.
        thread::sleep(Duration::from_secs(10));
        let barrier = std::sync::Barrier::new(count + 1);
        let elapsed = thread::scope(|scope| {
            let mut workers = Vec::new();
            for index in 0..count {
                let (barrier, video, root) = (&barrier, &video, &root);
                workers.push(scope.spawn(move || {
                    barrier.wait();
                    let output = root.join(format!("{index}.avif"));
                    run_vcs(video, &output, None, command::CaptureBackendPolicy::Libav).unwrap();
                }));
            }
            let started = Instant::now();
            barrier.wait();
            for worker in workers {
                worker.join().unwrap();
            }
            started.elapsed()
        });
        let reference = fs::read(root.join("0.avif")).unwrap();
        for index in 1..count {
            assert_eq!(
                fs::read(root.join(format!("{index}.avif"))).unwrap(),
                reference
            );
        }
        println!(
            "[service-parallel-bench] jobs={count} render={:.6}s",
            elapsed.as_secs_f64()
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(feature = "in-process-decode")]
    #[test]
    #[ignore = "compares bounded service workers on a queued batch; requires sample/input.mkv"]
    fn queued_service_jobs_and_cache_hits() {
        use std::sync::{
            Barrier, OnceLock,
            atomic::{AtomicUsize, Ordering},
        };

        let service = configure_benchmark_cpu_policy();
        let video = std::env::var_os("GT_BENCH_VIDEO")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("sample/input.mkv"));
        let root = temporary_test_dir("service-queue-benchmark");
        let count = std::env::var("GT_BENCH_BATCH_JOBS")
            .unwrap_or_else(|_| "10".into())
            .parse::<usize>()
            .unwrap();
        let worker_count = usize::from(service.jobs);
        assert!((1..=MAX_JOBS).contains(&count));
        assert!((1..=MAX_JOBS).contains(&worker_count));
        let policy = command::CaptureBackendPolicy::Libav;
        let vcs = vcs_for_job(&video, &root.join("unused.avif"), None, policy);
        let capture = command::Capture::plan(&vcs.args, Some(160), None, false).unwrap();
        let properties = capture.capture_plan().media();
        let media = command::MediaDescriptor {
            timing: properties.timing,
            duration_s: Some(properties.duration_s),
            width: Some(properties.width),
            height: Some(properties.height),
            codec: Some(properties.codec.clone()),
            source_time_base: Some(properties.source_time_base),
        };
        let source = source_descriptor(&fs::metadata(&video).unwrap()).unwrap();
        let scheduler = Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        };
        let jobs: Vec<_> = (0..count)
            .map(|index| Job {
                file: video.clone(),
                cache: root.join(format!("{index}.avif")),
                source: Some(source.clone()),
                media: Some(media.clone()),
                yazi_id: None,
                force_refresh: false,
                refresh_ids: HashMap::new(),
            })
            .collect();
        for job in &jobs {
            assert_eq!(scheduler.submit(job.clone()), SubmitResult::Queued);
        }
        // Age the service before submitting any work to its render workers.
        thread::sleep(Duration::from_secs(10));
        let claims = AtomicUsize::new(0);
        let barrier = Barrier::new(worker_count + 1);
        let started = OnceLock::<Instant>::new();
        let completed = Mutex::new(Vec::new());
        thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..worker_count {
                let (claims, barrier, started, completed, scheduler) =
                    (&claims, &barrier, &started, &completed, &scheduler);
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    // The fixed batch contains exactly `count` queued jobs;
                    // claims only stop these test workers after draining it.
                    while claims.fetch_add(1, Ordering::Relaxed) < count {
                        let job = scheduler.next();
                        let job_started = Instant::now();
                        let result = complete_job(scheduler, &job, policy,
                            |backend, control| vcs_for_job(&job.file, &job.cache, job.media.as_ref(), backend).run_with_control(control),
                            || publish_manifest(&job, policy));
                        assert_eq!(result.outcome, ServiceJobOutcome::Published);
                        let elapsed = started.get().unwrap().elapsed().as_secs_f64();
                        let render = job_started.elapsed().as_secs_f64();
                        completed.lock().unwrap().push((job.cache.clone(), elapsed));
                        println!("[service-queue-job] cache={} elapsed={elapsed:.6}s render={render:.6}s", job.cache.file_name().unwrap().to_string_lossy());
                    }
                }));
            }
            started.set(Instant::now()).unwrap();
            barrier.wait();
            for handle in handles {
                handle.join().unwrap();
            }
        });
        let completed = completed.into_inner().unwrap();
        assert_eq!(completed.len(), count);
        let first = completed
            .iter()
            .map(|(_, elapsed)| *elapsed)
            .fold(f64::INFINITY, f64::min);
        let total = completed
            .iter()
            .map(|(_, elapsed)| *elapsed)
            .fold(0.0, f64::max);
        let latest = completed
            .iter()
            .find(|(cache, _)| cache == &jobs.last().unwrap().cache)
            .unwrap()
            .1;
        let reference = std::env::var_os("GT_BENCH_REFERENCE_AVIF")
            .map(|path| fs::read(path).unwrap())
            .unwrap_or_else(|| fs::read(&jobs[0].cache).unwrap());
        for job in jobs {
            assert_eq!(fs::read(&job.cache).unwrap(), reference);
            assert_eq!(scheduler.submit(job), SubmitResult::Queued);
            let active = scheduler.next();
            let result = complete_job(
                &scheduler,
                &active,
                policy,
                |_, _| panic!("cached batch job rendered again"),
                || panic!("cached batch job republished"),
            );
            assert_eq!(result.outcome, ServiceJobOutcome::Reused);
        }
        assert!(scheduler.state.lock().unwrap().admission_order.is_empty());
        println!(
            "[service-queue-bench] jobs={count} workers={worker_count} first={first:.6}s latest={latest:.6}s total={total:.6}s"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(feature = "in-process-decode")]
    #[test]
    #[ignore = "measures ten real preview jobs in one process; requires sample/input.mkv"]
    fn repeated_service_jobs_and_cache_hits() {
        let video = std::env::var_os("GT_BENCH_VIDEO")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("sample/input.mkv"));
        let root = temporary_test_dir("service-warm-benchmark");
        let policy = command::CaptureBackendPolicy::Libav;
        configure_benchmark_cpu_policy();
        let vcs = vcs_for_job(&video, &root.join("unused.avif"), None, policy);
        let capture = command::Capture::plan(&vcs.args, Some(160), None, false).unwrap();
        let properties = capture.capture_plan().media();
        let media = command::MediaDescriptor {
            timing: properties.timing,
            duration_s: Some(properties.duration_s),
            width: Some(properties.width),
            height: Some(properties.height),
            codec: Some(properties.codec.clone()),
            source_time_base: Some(properties.source_time_base),
        };
        let source = source_descriptor(&fs::metadata(&video).unwrap()).unwrap();
        let scheduler = Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        };
        let mut reference = None;
        let paced = std::env::var_os("GT_BENCH_PACED").is_some();
        if paced {
            println!("[service-bench] ready");
        }
        let repetitions = std::env::var("GT_BENCH_REPETITIONS")
            .ok()
            .map(|value| value.parse::<usize>().unwrap())
            .unwrap_or(10);
        assert!((1..=1000).contains(&repetitions));
        for index in 0..repetitions {
            if paced {
                let mut line = String::new();
                assert!(std::io::stdin().read_line(&mut line).unwrap() > 0);
            }
            let job = Job {
                file: video.clone(),
                cache: root.join(format!("{index}.avif")),
                source: Some(source.clone()),
                media: Some(media.clone()),
                yazi_id: None,
                force_refresh: false,
                refresh_ids: HashMap::new(),
            };
            scheduler.submit(job.clone());
            let active = scheduler.next();
            let started = Instant::now();
            let result = complete_job(
                &scheduler,
                &active,
                policy,
                |backend, _| {
                    if std::env::var_os("GT_BENCH_PROFILE").is_some() {
                        let mut vcs = vcs_for_job(
                            &active.file,
                            &active.cache,
                            active.media.as_ref(),
                            backend,
                        );
                        vcs.profile = true;
                        vcs.run()
                    } else {
                        run_vcs(&active.file, &active.cache, active.media.as_ref(), backend)
                    }
                },
                || publish_manifest(&active, policy),
            );
            let render = started.elapsed().as_secs_f64();
            assert_eq!(result.outcome, ServiceJobOutcome::Published);
            let bytes = fs::read(&active.cache).unwrap();
            if let Some(reference) = &reference {
                assert_eq!(&bytes, reference);
            } else {
                reference = Some(bytes);
            }
            scheduler.submit(job);
            let active = scheduler.next();
            let started = Instant::now();
            let result = complete_job(
                &scheduler,
                &active,
                policy,
                |_, _| panic!("repeat request rendered again"),
                || panic!("repeat request republished"),
            );
            let cached = started.elapsed().as_secs_f64();
            assert_eq!(result.outcome, ServiceJobOutcome::Reused);
            println!("[service-bench] job={index} render={render:.6}s cached={cached:.6}s");
        }
        fs::remove_dir_all(root).unwrap();
    }

    pub(super) fn temporary_test_dir(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("gridthumb-{label}-{}", fastrand::u64(..)));
        fs::create_dir(&path).unwrap();
        path
    }

    #[test]
    fn cancelling_interactive_interest_preserves_anonymous_and_named_batch_requests() {
        for subscriber in [None, Some("batch-client".to_owned())] {
            let scheduler = Scheduler {
                state: Mutex::new(QueueState::default()),
                ready: Condvar::new(),
            };
            let mut batch = job("shared.avif");
            batch.yazi_id = subscriber.clone();
            scheduler.submit(batch);
            let mut preview = job("shared.avif");
            preview.yazi_id = Some("preview-client".to_owned());
            scheduler.submit_inner(preview, true);
            scheduler.cancel_preview("preview-client", Path::new("shared.avif"), None);
            assert_eq!(scheduler.next().cache, Path::new("shared.avif"));
            assert_eq!(
                scheduler.finish(Path::new("shared.avif")),
                subscriber.into_iter().collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn reselecting_a_shared_preview_prioritizes_it_and_eviction_releases_interest() {
        let scheduler = Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        };
        let mut oldest = job("oldest.avif");
        oldest.yazi_id = Some("preview-client".to_owned());
        scheduler.submit_inner(oldest.clone(), true);
        for index in 1..MAX_JOBS {
            scheduler.submit(job(&format!("batch-{index}.avif")));
        }
        scheduler.submit(job("replacement.avif"));
        assert!(scheduler.state.lock().unwrap().previews.is_empty());
        scheduler.submit_inner(oldest.clone(), true);
        scheduler.submit(job("newer-batch.avif"));
        assert_eq!(scheduler.submit_inner(oldest, true), SubmitResult::Shared);
        assert_eq!(scheduler.next().cache, Path::new("oldest.avif"));
        assert_eq!(
            scheduler.finish(Path::new("oldest.avif")),
            ["preview-client"]
        );
        assert!(scheduler.state.lock().unwrap().previews.is_empty());
    }

    #[test]
    fn interactive_protocol_uses_dds_sender_and_rejects_anonymous_changes() {
        let scheduler = Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        };
        let body =
            r#"{"file":"video.mkv","cache":"preview.avif","latest":true,"yazi_id":"different"}"#;
        assert!(submit_dds_message(&format!("{REQUEST_EVENT},0,0,{body}"), &scheduler).is_err());
        submit_dds_message(&format!("{REQUEST_EVENT},0,123,{body}"), &scheduler).unwrap();
        assert!(
            submit_dds_message(
                "vimg-gridthumb-cancel,0,0,{\"cache\":\"preview.avif\"}",
                &scheduler
            )
            .is_err()
        );
        submit_dds_message(
            "vimg-gridthumb-cancel,0,456,{\"cache\":\"preview.avif\",\"yazi_id\":\"123\"}",
            &scheduler,
        )
        .unwrap();
        assert_eq!(scheduler.next().cache, Path::new("preview.avif"));
        assert_eq!(scheduler.finish(Path::new("preview.avif")), ["123"]);
    }
}
