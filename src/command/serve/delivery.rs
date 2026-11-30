use super::{Job, Scheduler, SubmitResult, publish_yazi_event};
use anyhow::{Context, ensure};
use std::{
    path::{Path, PathBuf},
    sync::{OnceLock, mpsc},
    thread,
    time::{Duration, Instant},
};

pub(super) const SUBMIT: &str = "vimg-gridthumb-deliver";
const RECEIPT: &str = "gridthumb-delivery";

pub(super) fn session() -> &'static str {
    static SESSION: OnceLock<String> = OnceLock::new();
    SESSION.get_or_init(|| format!("{:016x}", fastrand::u64(..)))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DeliveryStatus {
    Accepted,
    Ready,
    Busy,
    Failed,
    Cancelled,
}

impl DeliveryStatus {
    fn name(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Ready => "ready",
            Self::Busy => "busy",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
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
    updated: Instant,
}

impl Delivery {
    pub(super) fn finish(&mut self, status: DeliveryStatus) {
        self.status = status;
        self.updated = Instant::now();
    }
}

impl Scheduler {
    fn deliver(&self, mut job: Job, sender: &str, number: u64) -> DeliveryStatus {
        let mut state = self.state.lock().unwrap();
        if let Some(previous) = state.deliveries.get_mut(sender) {
            if number < previous.number
                || (number == previous.number && job.cache != previous.cache)
            {
                return DeliveryStatus::Cancelled;
            }
            if number == previous.number {
                previous.updated = Instant::now();
                return previous.status;
            }
        }
        state.deliveries.retain(|_, record| {
            record.status == DeliveryStatus::Accepted
                || record.updated.elapsed() < Duration::from_secs(300)
        });
        // Admission, idempotency and the worker's completion are ordered by
        // the same queue lock, including cache hits and concurrent F5 requests.
        let cache = job.cache.clone();
        job.yazi_id = Some(sender.to_owned());
        let refresh = job.refresh;
        if refresh {
            job.refresh_ids = Some(std::collections::HashMap::from([(
                sender.to_owned(),
                number,
            )]));
        }
        let (result, interrupt) = self.admit(&mut state, job, true);
        let status = if result == SubmitResult::Busy {
            DeliveryStatus::Busy
        } else {
            DeliveryStatus::Accepted
        };
        state.deliveries.insert(
            sender.to_owned(),
            Delivery {
                number,
                refresh,
                cache,
                status,
                updated: Instant::now(),
            },
        );
        drop(state);
        if let Some(handle) = interrupt {
            handle.interrupt();
        }
        println!("[serve] DDS request: {}", result.protocol());
        status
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
    let job = Job::from_value(&body).context("invalid preview delivery")?;
    let status = scheduler.deliver(job, sender, number);
    replies.send(
        sender,
        RECEIPT,
        serde_json::json!({
            "session": session(), "request_id": number, "status": status.name()
        })
        .to_string(),
    )
}

// A slow ya pub-to cannot stall admission or cancellation on the ya sub pipe.
// Both handshake and delivery replies can be requested again if the queue fills.
pub(super) struct Replies(mpsc::SyncSender<(String, &'static str, String)>);

impl Replies {
    pub(super) fn start(ya: &Path) -> anyhow::Result<Self> {
        let (tx, rx) = mpsc::sync_channel::<(String, &'static str, String)>(32);
        let ya = ya.to_owned();
        thread::Builder::new()
            .name("gridthumb-dds-replies".into())
            .spawn(move || {
                for (receiver, event, payload) in rx {
                    if let Err(e) = publish_yazi_event(&ya, &receiver, event, &payload) {
                        eprintln!("[serve] Cannot send {event}: {e}");
                    }
                }
            })?;
        Ok(Self(tx))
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
    use super::*;
    use crate::command::serve::QueueState;
    use std::sync::{Condvar, Mutex};

    #[test]
    fn retransmission_observes_admission_and_completion_without_repeating_a_refresh() {
        let scheduler = Scheduler {
            state: Mutex::new(QueueState::default()),
            ready: Condvar::new(),
        };
        let (tx, rx) = mpsc::sync_channel(1);
        let replies = Replies(tx);
        let request = |sender: &str, number, refresh| {
            let body = serde_json::json!({
                "session":session(), "request_id":number, "file":"movie", "cache":"grid",
                "yazi_id":"999", "refresh":refresh
            });
            receive(&format!("{SUBMIT},0,{sender},{body}"), &scheduler, &replies).unwrap();
            let (receiver, event, reply) = rx.try_recv().unwrap();
            assert_eq!(receiver, sender);
            assert_eq!(event, RECEIPT);
            let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
            assert_eq!(reply["request_id"], number);
            reply["status"].as_str().unwrap().to_owned()
        };
        assert_eq!(request("12", 4, true), "accepted");
        let job = scheduler.next();
        assert_eq!(request("12", 4, true), "accepted");
        assert!(scheduler.state.lock().unwrap().reruns.is_empty());
        assert_eq!(request("34", 4, false), "accepted");
        scheduler.cancel_preview("12", &job.cache, Some(3));
        let (_, ids) = scheduler.finish_with_status(&job.cache, DeliveryStatus::Ready);
        assert_eq!(ids.len(), 2);
        assert_eq!(ids["12"], 4);
        assert_eq!(ids["34"], 4);
        assert_eq!(request("12", 4, true), "ready");
        assert!(scheduler.state.lock().unwrap().queued.is_empty());
        assert_eq!(request("12", 5, true), "accepted");
        assert_eq!(request("12", 4, true), "cancelled");
        scheduler.cancel_preview("12", &job.cache, Some(5));
        assert_eq!(request("12", 5, true), "cancelled");
        assert!(scheduler.state.lock().unwrap().queued.is_empty());
        receive(
            &format!("{SUBMIT},0,12,{{\"session\":\"previous-process\"}}"),
            &scheduler,
            &replies,
        )
        .unwrap();
        assert!(rx.try_recv().is_err());
        assert_eq!(request("12", 6, true), "accepted");
        assert_eq!(request("34", 5, true), "accepted");
        let ids = scheduler.next().refresh_ids.unwrap();
        assert_eq!(ids.len(), 2);
        assert_eq!(ids["12"], 6);
        assert_eq!(ids["34"], 5);
    }
}
