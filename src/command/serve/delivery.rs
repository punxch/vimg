use super::{Admission, Job, QueueState, Scheduler, SubmitResult, publish_yazi_event};
use anyhow::{Context, ensure};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, mpsc},
    thread,
    time::{Duration, Instant},
};

pub(super) const SUBMIT: &str = "vimg-gridthumb-deliver";
const RECEIPT: &str = "gridthumb-delivery";

pub(super) fn session() -> &'static str {
    static SESSION: OnceLock<String> = OnceLock::new();
    SESSION.get_or_init(|| format!("{:016x}", fastrand::u64(..)))
}

#[derive(Clone, Debug)]
pub(super) enum DeliveryStatus {
    Accepted,
    #[cfg(all(windows, feature = "in-process-decode"))]
    CheckingCache,
    Ready,
    Busy,
    Failed(Arc<str>),
    Cancelled,
}

impl DeliveryStatus {
    fn name(&self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            #[cfg(all(windows, feature = "in-process-decode"))]
            Self::CheckingCache => "accepted",
            Self::Ready => "ready",
            Self::Busy => "busy",
            Self::Failed(_) => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    fn pending(&self) -> bool {
        match self {
            Self::Accepted => true,
            #[cfg(all(windows, feature = "in-process-decode"))]
            Self::CheckingCache => true,
            _ => false,
        }
    }
}

// Each DDS sender owns one current interest. Retain its terminal receipt for
// lost replies; active captures remain queryable however long decoding takes.
pub(super) struct Delivery {
    pub(super) number: u64,
    pub(super) cache: PathBuf,
    pub(super) status: DeliveryStatus,
    pub(super) refresh: bool,
    current_selection: bool,
    updated: Instant,
}

impl Delivery {
    pub(super) fn matches_cancel(&self, cache: &Path, request_id: Option<u64>) -> bool {
        self.cache == cache && request_id.map_or(self.current_selection, |n| n == self.number)
    }

    pub(super) fn finish(&mut self, status: DeliveryStatus) {
        self.status = status;
        self.updated = Instant::now();
    }

    fn retain_for_replay(&self) -> bool {
        self.status.pending() || self.updated.elapsed() < Duration::from_secs(300)
    }
}

enum RequestMatch {
    Stale,
    Replay,
    Fresh,
}

fn classify_request(
    number: u64,
    cache: &Path,
    last_number: u64,
    last_cache: &Path,
) -> RequestMatch {
    use std::cmp::Ordering;
    match number.cmp(&last_number) {
        Ordering::Greater => RequestMatch::Fresh,
        Ordering::Equal if cache == last_cache => RequestMatch::Replay,
        _ => RequestMatch::Stale,
    }
}

// A pending numbered request is the sender's newest interest. An unnumbered
// request has no replay identity, so its sender may still query a prior receipt.
impl Admission {
    pub(super) fn supersede_previous_selection(&self, state: &mut QueueState) {
        if self.latest
            && let Some(sender) = &self.job.yazi_id
        {
            for records in [&mut state.deliveries, &mut state.rejected_deliveries] {
                if let Some(previous) = records.get_mut(sender) {
                    previous.current_selection = false;
                }
            }
        }
    }

    pub(super) fn replay(
        &self,
        state: &mut QueueState,
    ) -> Option<(SubmitResult, Option<DeliveryStatus>)> {
        let (number, _) = self.delivery.as_ref()?;
        let sender = self.job.yazi_id.as_ref().unwrap();
        let recorded = state
            .rejected_deliveries
            .get_mut(sender)
            .or_else(|| state.deliveries.get_mut(sender));
        let last = recorded.as_deref().map(|d| (d.number, d.cache.as_path()));
        #[cfg(all(windows, feature = "in-process-decode"))]
        let probing = state
            .native_drain
            .as_ref()
            .and_then(|native| native.pending.as_ref())
            .filter(|pending| pending.job.yazi_id.as_ref() == Some(sender))
            .and_then(|pending| {
                pending
                    .delivery
                    .as_ref()
                    .map(|(number, _)| (*number, pending.job.cache.as_path()))
            })
            .filter(|(number, _)| last.is_none_or(|(previous, _)| *number > previous));
        #[cfg(all(windows, feature = "in-process-decode"))]
        let last = probing.or(last);
        let (last_number, last_cache) = last?;
        match classify_request(*number, &self.job.cache, last_number, last_cache) {
            RequestMatch::Stale => Some((SubmitResult::Cancelled, Some(DeliveryStatus::Cancelled))),
            RequestMatch::Replay => {
                #[cfg(all(windows, feature = "in-process-decode"))]
                if probing.is_some() {
                    return Some((SubmitResult::Probing, None));
                }
                let previous = recorded.unwrap();
                previous.updated = Instant::now();
                Some((SubmitResult::Shared, Some(previous.status.clone())))
            }
            RequestMatch::Fresh => None,
        }
    }

    pub(super) fn record(
        &mut self,
        state: &mut QueueState,
        status: DeliveryStatus,
    ) -> Option<Receipt> {
        let Some((number, replies)) = self.delivery.take() else {
            if self.latest
                && matches!(status, DeliveryStatus::Accepted)
                && let Some(sender) = &self.job.yazi_id
                && let Some(previous) = state.deliveries.get_mut(sender)
                && matches!(previous.status, DeliveryStatus::Accepted)
            {
                // An unnumbered selection takes over the live preview. A frozen
                // check still owns its numbered receipt until it resolves or is withdrawn.
                previous.finish(DeliveryStatus::Cancelled);
            }
            return None;
        };
        state
            .deliveries
            .retain(|_, record| record.retain_for_replay());
        state
            .rejected_deliveries
            .retain(|_, record| record.retain_for_replay());
        let sender = self.job.yazi_id.as_ref().unwrap();
        let delivery = || Delivery {
            number,
            cache: self.job.cache.clone(),
            refresh: self.job.refresh_ids.get(sender) == Some(&number),
            status: status.clone(),
            current_selection: true,
            updated: Instant::now(),
        };
        // A previously reserved probe can finish after a newer request
        // received Busy while intake was closed. Keep both identities.
        let newer_rejection = state
            .rejected_deliveries
            .get(sender)
            .is_some_and(|d| d.number > number);
        if matches!(status, DeliveryStatus::Accepted) {
            if !newer_rejection {
                state.rejected_deliveries.remove(sender);
            }
            state.deliveries.insert(sender.clone(), delivery());
        } else if !newer_rejection {
            state.rejected_deliveries.insert(sender.clone(), delivery());
        }
        Some(Receipt {
            replies,
            sender: sender.clone(),
            number,
            status,
        })
    }
}

// Format and send after releasing the queue lock.
pub(super) struct Receipt {
    replies: Replies,
    sender: String,
    number: u64,
    status: DeliveryStatus,
}

impl Receipt {
    pub(super) fn send(self) {
        self.replies
            .receipt(&self.sender, self.number, &self.status);
    }
}

pub(super) fn receive(line: &str, scheduler: &Scheduler, replies: &Replies) -> anyhow::Result<()> {
    let mut fields = line.splitn(4, ',');
    ensure!(fields.next() == Some(SUBMIT), "unexpected delivery event");
    let _receiver = fields.next().context("missing receiver")?;
    let sender = fields.next().context("missing sender")?;
    ensure!(
        sender.parse::<u64>().is_ok_and(|n| n > 0),
        "delivery requires a DDS sender"
    );
    let body: serde_json::Value = serde_json::from_str(fields.next().context("missing request")?)?;
    if body["session"].as_str() != Some(session()) {
        // A client addressing the previous process must negotiate this session.
        return Ok(());
    }
    let number = body["request_id"]
        .as_u64()
        .filter(|n| *n > 0)
        .context("missing request id")?;
    let mut job = Job::from_value(&body).context("invalid preview delivery")?;
    job.yazi_id = Some(sender.to_owned());
    if std::mem::take(&mut job.force_refresh) {
        job.refresh_ids.insert(sender.to_owned(), number);
    }
    scheduler.submit_admission(Admission {
        job,
        latest: true,
        delivery: Some((number, replies.clone())),
        #[cfg(all(windows, feature = "in-process-decode"))]
        reserves_successor: false,
    });
    Ok(())
}

// A slow ya pub-to cannot stall admission or cancellation on the ya sub pipe.
// Both handshake and delivery replies can be requested again if the queue fills.
#[derive(Clone)]
pub(super) struct Replies(mpsc::SyncSender<(String, &'static str, String)>);

impl Replies {
    pub(super) fn receipt(&self, sender: &str, number: u64, status: &DeliveryStatus) {
        let mut body = serde_json::json!({
            "session": session(), "request_id": number, "status": status.name()
        });
        if let DeliveryStatus::Failed(error) = status {
            body["error"] = error.as_ref().into();
        }
        if let Err(error) = self.send(sender, RECEIPT, body.to_string()) {
            eprintln!("[serve] Cannot send delivery receipt: {error}");
        }
    }

    pub(super) fn start(
        ya: &Path,
        managed: Option<Arc<Scheduler>>,
    ) -> anyhow::Result<(Self, thread::JoinHandle<()>)> {
        let (tx, rx) = mpsc::sync_channel::<(String, &'static str, String)>(32);
        let ya = ya.to_owned();
        let worker = thread::Builder::new()
            .name("gridthumb-dds-replies".into())
            .spawn(move || {
                for (receiver, event, payload) in rx {
                    if let Err(e) =
                        publish_yazi_event(&ya, &receiver, event, &payload, managed.as_deref())
                    {
                        eprintln!("[serve] Cannot send {event}: {e}");
                    }
                }
            })?;
        Ok((Self(tx), worker))
    }

    pub(super) fn send(
        &self,
        receiver: &str,
        event: &'static str,
        body: String,
    ) -> anyhow::Result<()> {
        self.0
            .try_send((receiver.to_owned(), event, body))
            .map_err(|e| anyhow::anyhow!("{e}"))
    }
}

#[cfg(test)]
mod tests {
    #[cfg(all(windows, feature = "in-process-decode"))]
    mod native_drain;
    use super::*;
    use crate::command::{
        CaptureBackendPolicy,
        serve::{
            QueueState, REQUEST_EVENT, ServiceCompletion, ServiceJobOutcome, complete_job,
            manifest_path, publish_manifest, source_descriptor, submit_dds_message,
            tests::{cached_test_job, temporary_test_dir},
        },
    };
    use std::{
        fs,
        sync::{Condvar, Mutex},
    };

    fn new_service() -> Scheduler {
        Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        }
    }

    fn request(
        scheduler: &Scheduler,
        job: &Job,
        sender: &str,
        number: u64,
        refresh: bool,
    ) -> String {
        receipt(scheduler, job, sender, number, refresh)["status"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn receipt(
        scheduler: &Scheduler,
        job: &Job,
        sender: &str,
        number: u64,
        refresh: bool,
    ) -> serde_json::Value {
        let (tx, rx) = mpsc::sync_channel(1);
        receive(
            &delivery_line(job, sender, number, refresh),
            scheduler,
            &Replies(tx),
        )
        .unwrap();
        let reply = next_reply(&rx, sender, RECEIPT);
        assert_eq!(reply["request_id"], number);
        assert_eq!(reply["session"], session());
        reply
    }

    fn delivery_line(job: &Job, sender: &str, number: u64, refresh: bool) -> String {
        let body = serde_json::json!({
            "session":session(), "request_id":number, "file":job.file, "cache":job.cache,
            "yazi_id":"999", "refresh":refresh
        });
        format!("{SUBMIT},0,{sender},{body}")
    }

    fn next_reply(
        rx: &mpsc::Receiver<(String, &'static str, String)>,
        sender: &str,
        event: &str,
    ) -> serde_json::Value {
        let (receiver, kind, json) = rx
            .recv_timeout(Duration::from_secs(8))
            .expect("timed out waiting for DDS reply");
        assert_eq!((receiver.as_str(), kind), (sender, event));
        serde_json::from_str(&json).unwrap()
    }

    fn complete(scheduler: &Scheduler, job: &Job, renders: &mut usize) -> ServiceCompletion {
        let policy = CaptureBackendPolicy::Auto;
        complete_job(
            scheduler,
            job,
            policy,
            |_, _| {
                *renders += 1;
                // Write an AVIF header fixture; receipt persistence uses the real publisher.
                Ok(fs::write(&job.cache, b"\0\0\0\x18ftypavif")?)
            },
            || publish_manifest(job, policy),
        )
    }

    fn saved_receipts(job: &Job) -> serde_json::Value {
        let source = source_descriptor(&fs::metadata(&job.file).unwrap()).unwrap();
        let bytes = fs::read(manifest_path(&job.cache, &source)).unwrap();
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["refresh_ids"].clone()
    }

    #[test]
    fn managed_refresh_and_cache_hits_report_each_finished_run_once() {
        use crate::command::serve::wire::Phase;
        let scheduler = new_service();
        let root = temporary_test_dir("managed-cache");
        let fixture = cached_test_job(&root);
        let snapshot = || scheduler.state.lock().unwrap().snapshot(1);
        scheduler.set_gates(false, true);
        scheduler.submit(fixture.clone());
        let first = scheduler.next();
        assert_eq!(snapshot().jobs[0].phase, Phase::Running);
        scheduler.set_gates(true, true);
        legacy_refresh(&scheduler, &fixture);
        let rerun = snapshot();
        assert_eq!(rerun.jobs.len(), 1);
        assert_eq!(rerun.jobs[0].phase, Phase::Rerun);
        assert_eq!(rerun.jobs[0].file, first.file.to_string_lossy());
        let mut renders = 0;
        complete(&scheduler, &first, &mut renders);
        let paused = snapshot();
        assert_eq!(paused.jobs[0].phase, Phase::Queued);
        assert_eq!(paused.completed, 1);
        assert_eq!(paused.recent[0].phase, Phase::Completed);
        scheduler.set_gates(false, true);
        complete(&scheduler, &scheduler.next(), &mut renders);
        for _ in 0..20 {
            scheduler.submit(fixture.clone());
            complete(&scheduler, &scheduler.next(), &mut renders);
        }
        let done = snapshot();
        assert!(done.jobs.is_empty());
        assert_eq!(renders, 2);
        assert_eq!((done.completed, done.failed), (22, 0));
        assert_eq!(done.recent.len(), 20);
        assert!(done.recent.iter().all(|row| row.phase == Phase::Cached));
        fs::remove_dir_all(root).unwrap();
    }

    fn legacy_refresh(service: &Scheduler, job: &Job) {
        let body =
            serde_json::json!({"file":job.file,"cache":job.cache,"latest":true,"refresh":true});
        submit_dds_message(&format!("{REQUEST_EVENT},0,56,{body}"), service).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn only_the_remaining_interactive_request_receives_numbered_ready() {
        use crate::command::serve::{CANCEL_EVENT, notify_yazi};
        use std::collections::HashMap;

        let scheduler = new_service();
        let root = temporary_test_dir("numbered-shared-preview");
        let fixture = cached_test_job(&root);
        let send = |sender: &str, number| request(&scheduler, &fixture, sender, number, false);
        let first_id = 17;
        let second_id = 42;
        assert_eq!(send("12", first_id), "accepted");
        let job = scheduler.next();
        let policy = CaptureBackendPolicy::Auto;
        let result = complete_job(
            &scheduler,
            &job,
            policy,
            |_, run| {
                run.with_waiting_encoder(|| {
                    assert_eq!(send("34", second_id), "accepted");
                    let body = serde_json::json!({"cache": job.cache, "request_id": first_id});
                    submit_dds_message(&format!("{CANCEL_EVENT},0,12,{body}"), &scheduler).unwrap();
                })
            },
            || publish_manifest(&job, policy),
        );
        assert_eq!(result.outcome, ServiceJobOutcome::Published);
        assert_eq!(
            result.delivery_numbers,
            HashMap::from([("34".to_owned(), second_id)])
        );

        let mut notifications = Vec::new();
        notify_yazi(&job, &result, |receiver, event, payload| {
            let payload: serde_json::Value = serde_json::from_str(payload)?;
            notifications.push((receiver.to_owned(), event.to_owned(), payload));
            Ok(())
        });
        assert_eq!(
            notifications,
            [(
                "34".to_owned(),
                "gridthumb-avif-ready".to_owned(),
                serde_json::json!({
                    "file": fixture.file, "cache": fixture.cache,
                    "request_id": second_id, "session": session()
                })
            )]
        );
        assert_eq!(send("12", first_id), "cancelled");
        assert_eq!(send("34", second_id), "ready");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn retransmission_observes_admission_and_completion_without_repeating_a_refresh() {
        let scheduler = new_service();
        let root = temporary_test_dir("delivery-retry");
        let fixture = cached_test_job(&root);
        let send =
            |sender: &str, number, refresh| request(&scheduler, &fixture, sender, number, refresh);
        // Older, independent work will run next if retries and cancellation created no jobs.
        let next_file = Job {
            cache: root.join("other.avif"),
            ..fixture.clone()
        };
        scheduler.submit(next_file.clone());
        let mut renders = 0;
        assert_eq!(send("12", 4, true), "accepted");
        assert_eq!(send("12", 4, true), "accepted");
        let job = scheduler.next();
        assert_eq!(send("12", 4, true), "accepted");
        assert_eq!(send("34", 4, false), "accepted");
        scheduler.cancel_preview("12", &job.cache, Some(3));
        let result = complete(&scheduler, &job, &mut renders);
        assert_eq!(result.outcome, ServiceJobOutcome::Published);
        assert_eq!(result.delivery_numbers["12"], 4);
        assert_eq!(result.delivery_numbers["34"], 4);
        assert_eq!(saved_receipts(&job), serde_json::json!({"12":4}));
        assert_eq!(send("12", 4, true), "ready");
        assert_eq!(send("34", 4, false), "ready");
        assert_eq!(send("12", 5, true), "accepted");
        assert_eq!(send("12", 4, true), "cancelled");
        scheduler.cancel_preview("12", &job.cache, Some(5));
        assert_eq!(send("12", 5, true), "cancelled");
        assert_eq!(scheduler.next().cache, next_file.cache);
        assert_eq!(renders, 1);
        let (tx, rx) = mpsc::sync_channel(1);
        receive(
            &format!("{SUBMIT},0,12,{{\"session\":\"previous-process\"}}"),
            &scheduler,
            &Replies(tx),
        )
        .unwrap();
        assert!(rx.try_recv().is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ordinary_reselection_keeps_the_queued_refresh_and_its_receipt() {
        let service = new_service();
        let root = temporary_test_dir("refresh-then-peek");
        let job = cached_test_job(&root);
        publish_manifest(&job, CaptureBackendPolicy::Auto).unwrap();
        assert_eq!(request(&service, &job, "12", 4, true), "accepted");
        assert_eq!(request(&service, &job, "12", 5, false), "accepted");

        let mut renders = 0;
        let result = complete(&service, &service.next(), &mut renders);
        assert_eq!(result.outcome, ServiceJobOutcome::Published);
        assert_eq!(result.delivery_numbers["12"], 5);
        assert_eq!(saved_receipts(&job), serde_json::json!({"12":4}));
        assert_eq!(renders, 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn legacy_refresh_after_ordinary_reselection_preserves_the_f5_across_restart() {
        for behind_active_job in [false, true] {
            let root = temporary_test_dir("reselect-legacy-restart");
            let job = cached_test_job(&root);
            publish_manifest(&job, CaptureBackendPolicy::Auto).unwrap();
            let service = new_service();
            let active = behind_active_job.then(|| {
                assert_eq!(request(&service, &job, "78", 1, false), "accepted");
                service.next()
            });
            assert_eq!(request(&service, &job, "12", 3, true), "accepted");
            assert_eq!(request(&service, &job, "12", 4, true), "accepted");
            assert_eq!(request(&service, &job, "12", 5, false), "accepted");
            legacy_refresh(&service, &job);

            let mut renders = 0;
            if let Some(active) = active {
                assert_eq!(
                    complete(&service, &active, &mut renders).outcome,
                    ServiceJobOutcome::Reused
                );
            }
            let refreshed = complete(&service, &service.next(), &mut renders);
            assert_eq!(refreshed.outcome, ServiceJobOutcome::Published);
            assert_eq!(refreshed.delivery_numbers["12"], 5);
            assert!(refreshed.subscribers.iter().any(|id| id == "56"));
            assert_eq!(saved_receipts(&job), serde_json::json!({"12":4}));
            assert_eq!(renders, 1);

            let restarted = new_service();
            assert_eq!(request(&restarted, &job, "12", 4, true), "accepted");
            assert_eq!(
                complete(&restarted, &restarted.next(), &mut renders).outcome,
                ServiceJobOutcome::Reused
            );
            assert_eq!(request(&restarted, &job, "12", 4, true), "ready");
            assert_eq!(
                renders, 1,
                "replaying the published F5 must not encode again"
            );
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn mixed_refreshes_force_one_render_and_remember_numbered_requests_after_restart() {
        for already_running in [false, true] {
            for legacy_first in [false, true] {
                let root = temporary_test_dir("mixed-refresh");
                let job = cached_test_job(&root);
                let mut renders = 0;
                let numbered = |service: &Scheduler| {
                    assert_eq!(request(service, &job, "12", 6, true), "accepted");
                    assert_eq!(request(service, &job, "34", 5, true), "accepted");
                };
                let initial = new_service();
                numbered(&initial);
                assert_eq!(
                    complete(&initial, &initial.next(), &mut renders).outcome,
                    ServiceJobOutcome::Published
                );

                let service = new_service();
                let active = already_running.then(|| {
                    assert_eq!(request(&service, &job, "78", 1, false), "accepted");
                    service.next()
                });
                if legacy_first {
                    legacy_refresh(&service, &job);
                }
                numbered(&service);
                if !legacy_first {
                    legacy_refresh(&service, &job);
                }
                if let Some(active) = active {
                    assert_eq!(
                        complete(&service, &active, &mut renders).outcome,
                        ServiceJobOutcome::Reused
                    );
                }
                let refreshed = complete(&service, &service.next(), &mut renders);
                assert_eq!(
                    refreshed.outcome,
                    ServiceJobOutcome::Published,
                    "legacy F5 must render even with matching receipts"
                );
                assert!(refreshed.subscribers.iter().any(|id| id == "56"));
                assert_eq!(refreshed.delivery_numbers["12"], 6);
                assert_eq!(refreshed.delivery_numbers["34"], 5);
                assert_eq!(saved_receipts(&job), serde_json::json!({"12":6,"34":5}));

                let restarted = new_service();
                numbered(&restarted);
                assert_eq!(
                    complete(&restarted, &restarted.next(), &mut renders).outcome,
                    ServiceJobOutcome::Reused
                );
                assert_eq!(request(&restarted, &job, "12", 6, true), "ready");
                assert_eq!(request(&restarted, &job, "34", 5, true), "ready");
                assert_eq!(
                    renders, 2,
                    "one initial render and one mixed-client refresh"
                );
                fs::remove_dir_all(root).unwrap();
            }
        }
    }
}
