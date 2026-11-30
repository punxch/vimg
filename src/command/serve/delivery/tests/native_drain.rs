use super::*;
use crate::command::{
    MediaDescriptor,
    frame_schedule::Rational,
    native_drain::EncoderGate,
    serve::{CANCEL_EVENT, notify_yazi, vcs_for_job},
};
use clap::Parser;
use std::{path::PathBuf, sync::Arc, thread, time::Duration};

const TIMEOUT: Duration = Duration::from_secs(8);
const POLICY: CaptureBackendPolicy = CaptureBackendPolicy::Libav;

struct Service {
    scheduler: Arc<Scheduler>,
    root: PathBuf,
}

impl Service {
    fn new() -> Self {
        let scheduler = crate::command::Serve::try_parse_from(["serve"])
            .unwrap()
            .scheduler();
        let root = temporary_test_dir("native-drain");
        // 2 s of 32x32 H.264 at 20 fps, with a 1/1000 Matroska time base.
        fs::write(
            root.join("video.mkv"),
            include_bytes!("../../../../../tests/fixtures/preview-drain.mkv"),
        )
        .unwrap();
        Self { scheduler, root }
    }

    fn job(&self, name: &str) -> Job {
        Job::from_value(&serde_json::json!({
            "file": self.root.join("video.mkv"),
            "cache": self.root.join(name)
        }))
        .unwrap()
    }

    fn submit(&self, job: &Job, sender: &str, number: u64) {
        assert_eq!(
            request(&self.scheduler, job, sender, number, false),
            "accepted"
        );
    }

    fn cancel(&self, job: &Job, sender: &str, number: u64) {
        let body = serde_json::json!({"cache": job.cache, "request_id": number});
        submit_dds_message(
            &format!("{CANCEL_EVENT},0,{sender},{body}"),
            &self.scheduler,
        )
        .unwrap();
    }

    fn render(
        &self,
        expected: &Job,
        gate: Option<EncoderGate>,
        waiting: Option<mpsc::Sender<()>>,
    ) -> mpsc::Receiver<ServiceCompletion> {
        let scheduler = self.scheduler.clone();
        let cache = expected.cache.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let job = scheduler.next();
            assert_eq!(job.cache, cache);
            let result = complete_job(
                &scheduler,
                &job,
                POLICY,
                |backend, control| {
                    let run = control.native.as_ref().unwrap();
                    *run.encoder_gate.lock().unwrap() = gate;
                    *run.waiting_for_cleanup.lock().unwrap() = waiting;
                    let media = MediaDescriptor {
                        duration_s: Some(2.0),
                        width: Some(32),
                        height: Some(32),
                        codec: Some("h264".into()),
                        source_time_base: Some(Rational::new(1, 1000)),
                    };
                    vcs_for_job(&job.file, &job.cache, Some(&media), backend)
                        .run_with_control(control)
                },
                || publish_manifest(&job, POLICY),
            );
            let _ = tx.send(result);
        });
        rx
    }

    fn at_encoder_eof(&self, job: &Job) -> (mpsc::Sender<()>, mpsc::Receiver<ServiceCompletion>) {
        let (entered, at_eof) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let result = self.render(
            job,
            Some(EncoderGate {
                entered,
                release: gate,
            }),
            None,
        );
        at_eof
            .recv_timeout(TIMEOUT)
            .expect("all grids reached the native encoder");
        (release, result)
    }

    fn temporary_outputs(&self) -> Vec<PathBuf> {
        fs::read_dir(&self.root)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .ends_with(".tmp.avif")
            })
            .collect()
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn assert_cancelled(result: &mpsc::Receiver<ServiceCompletion>) {
    let result = result
        .recv_timeout(TIMEOUT)
        .expect("cancelled worker remained occupied");
    assert_eq!(result.outcome, ServiceJobOutcome::Cancelled);
    assert!(result.subscribers.is_empty() && result.delivery_numbers.is_empty());
}

fn assert_ready(job: &Job, result: mpsc::Receiver<ServiceCompletion>, sender: &str, number: u64) {
    let result = result.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(result.outcome, ServiceJobOutcome::Published);
    assert_eq!(
        result.delivery_numbers,
        std::collections::HashMap::from([(sender.to_owned(), number)])
    );
    let mut notifications = Vec::new();
    notify_yazi(job, &result, |receiver, event, json| {
        let body: serde_json::Value = serde_json::from_str(json)?;
        notifications.push((
            receiver.to_owned(),
            event.to_owned(),
            body["request_id"].as_u64(),
        ));
        Ok(())
    });
    assert_eq!(
        notifications,
        [(
            sender.to_owned(),
            "gridthumb-avif-ready".to_owned(),
            Some(number)
        )]
    );
    assert!(job.cache.is_file());
    let source = source_descriptor(&fs::metadata(&job.file).unwrap()).unwrap();
    assert!(manifest_path(&job.cache, &source).is_file());
}

#[test]
fn multiple_workers_and_explicit_ffmpeg_keep_synchronous_cleanup() {
    for args in [
        ["serve", "--jobs", "2"],
        ["serve", "--capture-backend", "ffmpeg"],
    ] {
        let scheduler = crate::command::Serve::try_parse_from(args)
            .unwrap()
            .scheduler();
        assert!(scheduler.state.lock().unwrap().native_drain.is_none());
    }
}

#[test]
fn shared_native_encoder_finishes_for_the_remaining_subscriber() {
    let service = Service::new();
    let job = service.job("shared.avif");
    service.submit(&job, "12", 17);
    let (release, result) = service.at_encoder_eof(&job);
    service.submit(&job, "34", 42);
    service.cancel(&job, "12", 17);
    assert!(matches!(result.try_recv(), Err(mpsc::TryRecvError::Empty)));
    drop(release);
    assert_ready(&job, result, "34", 42);
    assert_eq!(
        request(&service.scheduler, &job, "12", 17, false),
        "cancelled"
    );
    assert!(service.temporary_outputs().is_empty());
}

#[test]
fn native_drain_reserves_the_cache_until_cleanup_then_runs_one_reselection() {
    let service = Service::new();
    let job = service.job("same.avif");
    service.submit(&job, "12", 1);
    let (release, result) = service.at_encoder_eof(&job);
    let old = service.temporary_outputs();
    assert_eq!(old.len(), 1);
    // A Windows reader can keep the temporary AVIF alive after SVT exits.
    use std::os::windows::fs::OpenOptionsExt;
    let reader = fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(&old[0])
        .unwrap();
    service.cancel(&job, "12", 1);
    assert_cancelled(&result);
    service.submit(&job, "12", 2);
    service.submit(&job, "12", 3);
    {
        let state = service.scheduler.state.lock().unwrap();
        assert!(state.active.contains_key(&job.cache) && state.jobs.contains(&job.cache));
        assert!(state.queued.is_empty() && state.reruns.contains_key(&job.cache));
    }
    assert!(old[0].is_file() && !job.cache.exists());
    let next = service.render(&job, None, None);
    drop(release);
    assert!(matches!(
        next.recv_timeout(Duration::from_millis(200)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    assert!(old[0].is_file() && !job.cache.exists());
    assert!(
        service
            .scheduler
            .state
            .lock()
            .unwrap()
            .reruns
            .contains_key(&job.cache)
    );
    drop(reader);
    assert_ready(&job, next, "12", 3);
    assert!(service.temporary_outputs().is_empty());
    assert!(service.scheduler.state.lock().unwrap().jobs.is_empty());
}

#[test]
fn switching_again_cancels_a_preview_waiting_after_its_first_native_window() {
    let service = Service::new();
    let a = service.job("a.avif");
    let b = service.job("b.avif");
    let c = service.job("c.avif");
    service.submit(&a, "12", 1);
    let (release, result) = service.at_encoder_eof(&a);
    service.submit(&b, "12", 2);
    assert_cancelled(&result);
    let (started, first_window) = mpsc::channel();
    let middle = service.render(&b, None, Some(started));
    first_window.recv_timeout(TIMEOUT).unwrap();
    service.submit(&c, "12", 3);
    assert_cancelled(&middle);
    let (started, first_window) = mpsc::channel();
    let last = service.render(&c, None, Some(started));
    first_window.recv_timeout(TIMEOUT).unwrap();
    assert!(matches!(
        last.recv_timeout(Duration::from_millis(200)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    assert_eq!(service.temporary_outputs().len(), 1);
    assert!(!a.cache.exists() && !b.cache.exists() && !c.cache.exists());
    drop(release);
    assert_ready(&c, last, "12", 3);
    assert!(service.temporary_outputs().is_empty());
    assert!(!a.cache.exists() && !b.cache.exists());
}
