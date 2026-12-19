use super::*;
use crate::command::encode::native_test;
use crate::command::{
    MediaDescriptor, Serve,
    frame_schedule::Rational,
    native_drain::testing::{self, Gate, Window},
    serve::{CANCEL_EVENT, PING_EVENT, ServiceTask, notify_yazi, read_dds_stream, vcs_for_job},
};
use clap::Parser;
use std::{
    collections::HashMap, os::windows::fs::OpenOptionsExt, path::PathBuf, sync::Arc, thread,
    time::Duration,
};

const TIMEOUT: Duration = Duration::from_secs(8);
const QUIET: Duration = Duration::from_millis(200);

fn gate() -> (Gate, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered, at_gate) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    (
        Gate {
            entered,
            release: wait,
        },
        at_gate,
        release,
    )
}

fn pause_probe(temporary: &Path) -> (mpsc::Receiver<()>, mpsc::Sender<()>, mpsc::Receiver<()>) {
    let (before_check, checking, resume) = gate();
    let (applied, done) = mpsc::channel();
    testing::RECOVERY_PROBES.lock().unwrap().insert(
        temporary.to_owned(),
        testing::ProbeGate {
            before_check,
            applied,
        },
    );
    (checking, resume, done)
}

fn pause_cache_check(job: &Job) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (check, entered, resume) = gate();
    testing::CACHE_CHECKS
        .lock()
        .unwrap()
        .insert(job.cache.clone(), check);
    (entered, resume)
}

#[derive(Default)]
struct Hooks {
    before_job: Option<Gate>,
    eof: Option<Gate>,
    before_publish: Option<Gate>,
    before_remove: Option<Gate>,
    removed_before_render: Option<PathBuf>,
}

struct Service {
    scheduler: Arc<Scheduler>,
    root: PathBuf,
    hooks: Arc<Mutex<HashMap<PathBuf, Hooks>>>,
    after_delivery: Arc<Mutex<HashMap<PathBuf, Gate>>>,
    rendered: mpsc::Receiver<PathBuf>,
    completed: mpsc::Receiver<(PathBuf, ServiceCompletion)>,
    windows: mpsc::Receiver<(PathBuf, Window)>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Service {
    fn new(args: &[&str]) -> Self {
        Self::in_directory(args, temporary_test_dir("native-drain"))
    }

    fn in_directory(args: &[&str], root: PathBuf) -> Self {
        let serve = Serve::try_parse_from(args).unwrap();
        let policy = serve.capture_backend;
        let scheduler = serve.scheduler();
        fs::write(
            root.join("video.mkv"),
            include_bytes!("../../../../../tests/fixtures/preview-drain.mkv"),
        )
        .unwrap();
        let jobs = Arc::clone(&scheduler);
        let hooks = Arc::new(Mutex::new(HashMap::<PathBuf, Hooks>::new()));
        let worker_hooks = Arc::clone(&hooks);
        let after_delivery = Arc::new(Mutex::new(HashMap::<PathBuf, Gate>::new()));
        let delivery_gates = Arc::clone(&after_delivery);
        let stop = root.join("stop");
        let (start, rendered) = mpsc::channel();
        let (done, completed) = mpsc::channel();
        let (window, windows) = mpsc::channel();
        let worker = thread::spawn(move || {
            let send = |cache: PathBuf, result: ServiceCompletion| {
                if result.subscribers.is_empty() && result.outcome != ServiceJobOutcome::Cancelled {
                    return;
                }
                let gate = delivery_gates.lock().unwrap().remove(&cache);
                let _ = done.send((cache, result));
                if let Some(gate) = gate {
                    gate.wait();
                }
            };
            while let Some(task) = jobs.next_task() {
                let job = match task {
                    ServiceTask::Process(job) => job,
                    ServiceTask::CheckCleanup(waiters) => {
                        let (job, result) = waiters.resolve(&jobs, policy);
                        send(job.cache, result);
                        continue;
                    }
                };
                if job.cache == stop {
                    return;
                }
                let mut hooks = worker_hooks
                    .lock()
                    .unwrap()
                    .remove(&job.cache)
                    .unwrap_or_default();
                if let Some(gate) = hooks.before_job.take() {
                    gate.wait();
                }
                let result = complete_job(
                    &jobs,
                    &job,
                    policy,
                    |backend, control| {
                        if let Some(old) = hooks.removed_before_render {
                            assert!(
                                fs::symlink_metadata(old)
                                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
                                "same-key render started before its old temporary file was removed"
                            );
                        }
                        testing::ENCODER_EOF.set(hooks.eof);
                        testing::BEFORE_PUBLISH.set(hooks.before_publish);
                        testing::BEFORE_REMOVE.set(hooks.before_remove);
                        let key = job.cache.clone();
                        let window = window.clone();
                        testing::WINDOW.set(Some(Arc::new(move |event| {
                            let _ = window.send((key.clone(), event));
                        })));
                        let _ = start.send(job.cache.clone());
                        // The fixture is 2 s of 32x32 H.264 at 20 fps.
                        let media = MediaDescriptor {
                            timing: Default::default(),
                            duration_s: Some(2.0),
                            width: Some(32),
                            height: Some(32),
                            codec: Some("h264".into()),
                            source_time_base: Some(Rational::new(1, 1000)),
                        };
                        vcs_for_job(&job.file, &job.cache, Some(&media), backend)
                            .run_with_control(control)
                    },
                    || publish_manifest(&job, policy),
                );
                send(job.cache, result);
            }
        });
        Self {
            scheduler,
            root,
            hooks,
            after_delivery,
            rendered,
            completed,
            windows,
            worker: Some(worker),
        }
    }

    fn job(&self, name: &str) -> Job {
        Job::from_value(&serde_json::json!({
            "file": self.root.join("video.mkv"), "cache": self.root.join(name)
        }))
        .unwrap()
    }

    fn submit(&self, job: &Job, sender: &str, number: u64) {
        assert_eq!(
            request(&self.scheduler, job, sender, number, false),
            "accepted"
        );
    }

    fn cancel(&self, job: &Job, sender: &str, number: impl Into<Option<u64>>) {
        let mut body = serde_json::json!({"cache": job.cache});
        if let Some(number) = number.into() {
            body["request_id"] = number.into();
        }
        submit_dds_message(
            &format!("{CANCEL_EVENT},0,{sender},{body}"),
            &self.scheduler,
        )
        .unwrap();
    }

    fn pause(&self, job: &Job, after_exit: bool, number: u64) -> mpsc::Sender<()> {
        let (point, entered, release) = gate();
        let mut hooks = self.hooks.lock().unwrap();
        let hook = hooks.entry(job.cache.clone()).or_default();
        if after_exit {
            hook.before_publish = Some(point);
        } else {
            hook.eof = Some(point);
        }
        drop(hooks);
        self.submit(job, "12", number);
        entered.recv_timeout(TIMEOUT).unwrap();
        self.expect_render(job);
        release
    }

    fn expect_render(&self, job: &Job) {
        assert_eq!(self.rendered.recv_timeout(TIMEOUT).unwrap(), job.cache);
    }

    fn pause_before_job(&self, job: &Job) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (point, entered, resume) = gate();
        self.hooks
            .lock()
            .unwrap()
            .entry(job.cache.clone())
            .or_default()
            .before_job = Some(point);
        (entered, resume)
    }

    fn obstruct_cleanup(&self, job: &Job, number: u64) -> (PathBuf, mpsc::Sender<()>) {
        let (before_remove, at_remove, allow_remove) = gate();
        self.hooks
            .lock()
            .unwrap()
            .entry(job.cache.clone())
            .or_default()
            .before_remove = Some(before_remove);
        let release = self.pause(job, true, number);
        let old = self.temporary_outputs().pop().unwrap();
        self.cancel(job, "12", number);
        drop(release);
        self.cancelled(job);
        at_remove.recv_timeout(TIMEOUT).unwrap();
        // A nonempty directory produces a permanent deletion error on Windows.
        fs::remove_file(&old).unwrap();
        fs::create_dir(&old).unwrap();
        fs::write(old.join("occupied"), b"x").unwrap();
        self.discard_finished_windows(job);
        (old, allow_remove)
    }

    fn completion(&self, job: &Job) -> ServiceCompletion {
        let (cache, result) = self.completed.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(cache, job.cache);
        result
    }

    fn cancelled(&self, job: &Job) {
        let result = self.completion(job);
        assert_eq!(result.outcome, ServiceJobOutcome::Cancelled);
        assert!(result.subscribers.is_empty() && result.delivery_numbers.is_empty());
    }

    fn delivered(&self, job: &Job, sender: &str, number: u64, old_temporary: Option<&Path>) {
        let result = self.completion(job);
        let (event, receipt) = if old_temporary.is_some() {
            assert!(
                matches!(&result.outcome, ServiceJobOutcome::Failed(reason) if reason.contains("cannot remove")),
                "{:?}",
                result.outcome
            );
            ("gridthumb-avif-failed", "failed")
        } else {
            assert_eq!(result.outcome, ServiceJobOutcome::Published);
            ("gridthumb-avif-ready", "ready")
        };
        assert_eq!(
            result.delivery_numbers,
            HashMap::from([(sender.to_owned(), number)])
        );
        let mut notifications = Vec::new();
        notify_yazi(job, &result, |receiver, event, json| {
            let body: serde_json::Value = serde_json::from_str(json)?;
            assert_eq!(body["cache"], serde_json::json!(job.cache));
            assert_eq!(body["session"], session());
            if let Some(path) = old_temporary {
                let error = body["error"]
                    .as_str()
                    .expect("DDS failed must include an error");
                assert!(
                    error.contains(path.to_str().unwrap()),
                    "missing {} in {error}",
                    path.display()
                );
            }
            notifications.push((
                receiver.to_owned(),
                event.to_owned(),
                body["request_id"].as_u64(),
            ));
            Ok(())
        });
        assert_eq!(
            notifications,
            [(sender.to_owned(), event.to_owned(), Some(number))]
        );
        let replay = super::receipt(&self.scheduler, job, sender, number, false);
        assert_eq!(replay["status"], receipt);
        if let ServiceJobOutcome::Failed(reason) = &result.outcome {
            assert_eq!(replay["error"].as_str(), Some(reason.as_str()));
        } else {
            assert!(replay.get("error").is_none());
        }
        let source = source_descriptor(&fs::metadata(&job.file).unwrap()).unwrap();
        assert_eq!(job.cache.is_file(), old_temporary.is_none());
        assert_eq!(
            manifest_path(&job.cache, &source).is_file(),
            old_temporary.is_none()
        );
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

    fn window(&self, job: &Job, event: Window) {
        assert_eq!(
            self.windows.recv_timeout(TIMEOUT).unwrap(),
            (job.cache.clone(), event)
        );
    }

    fn discard_finished_windows(&self, job: &Job) {
        for (key, _) in self.windows.try_iter() {
            assert_eq!(key, job.cache);
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.scheduler.submit(self.job("stop"));
        if !thread::panicking() {
            self.worker.take().unwrap().join().unwrap();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn assert_quiet<T>(rx: &mpsc::Receiver<T>) {
    assert!(matches!(
        rx.recv_timeout(QUIET),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
}

fn while_check_is_paused<T: Send + 'static>(operation: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, result) = mpsc::channel();
    thread::spawn(move || {
        let _ = done.send(operation());
    });
    result
        .recv_timeout(TIMEOUT)
        .expect("DDS operation blocked on the paused cache check")
}

native_test! {
    fn multiple_workers_and_explicit_ffmpeg_keep_synchronous_cleanup() {
        for args in [["serve", "--jobs", "2"], ["serve", "--capture-backend", "ffmpeg"]] {
            let service = Service::new(&args);
            let job = service.job("sync.avif");
            let release = service.pause(&job, false, 1);
            service.cancel(&job, "12", 1);
            assert_quiet(&service.completed);
            drop(release);
            service.cancelled(&job);
            assert!(service.temporary_outputs().is_empty());
        }
    }
}

native_test! {
    fn shared_native_encoder_finishes_for_the_remaining_subscriber() {
        let service = Service::new(&["serve"]);
        let job = service.job("shared.avif");
        let release = service.pause(&job, false, 1);
        service.submit(&job, "34", 42);
        service.cancel(&job, "12", 1);
        drop(release);
        service.delivered(&job, "34", 42, None);
        assert_eq!(request(&service.scheduler, &job, "12", 1, false), "cancelled");
        assert_quiet(&service.rendered);
        assert!(service.temporary_outputs().is_empty());
    }
}

fn check_reselection(after_exit: bool) {
    let service = Service::new(&["serve"]);
    let job = service.job("same.avif");
    let release = service.pause(&job, after_exit, 1);
    let old = service.temporary_outputs();
    assert_eq!(old.len(), 1);
    let reader = fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(&old[0])
        .unwrap();
    service.cancel(&job, "12", 1);
    if after_exit {
        // Both the encoder and capture workers have joined, publication has not begun.
        drop(release);
        service.cancelled(&job);
    } else {
        service.cancelled(&job);
        drop(release);
    }
    service
        .hooks
        .lock()
        .unwrap()
        .entry(job.cache.clone())
        .or_default()
        .removed_before_render = Some(old[0].clone());
    service.submit(&job, "12", 2);
    service.submit(&job, "12", 3);
    assert_quiet(&service.rendered);
    assert!(old[0].is_file() && !job.cache.exists());
    assert_eq!(
        request(&service.scheduler, &job, "12", 3, false),
        "accepted"
    );
    drop(reader);
    service.expect_render(&job);
    service.delivered(&job, "12", 3, None);
    assert!(service.temporary_outputs().is_empty());
    assert_quiet(&service.rendered);
    assert!(matches!(
        service.completed.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
}

native_test! {
    fn managed_stop_waits_for_the_cancelled_native_output_to_be_removed() {
        let service = Service::new(&["serve"]);
        service.scheduler.set_gates(false, true);
        let job = service.job("stop-active.avif");
        let release = service.pause(&job, true, 1);
        let old = service.temporary_outputs();
        let reader = fs::OpenOptions::new().read(true).share_mode(3).open(&old[0]).unwrap();
        service.scheduler.stop();
        drop(release);
        service.cancelled(&job);
        let queue = Arc::clone(&service.scheduler);
        let (tx, rx) = mpsc::channel();
        let cleanup = thread::spawn(move || {
            queue.wait_for_cleanup();
            tx.send(()).unwrap();
        });
        assert_quiet(&rx);
        drop(reader);
        rx.recv_timeout(TIMEOUT).unwrap();
        cleanup.join().unwrap();
        assert!(service.temporary_outputs().is_empty());
        assert!(!job.cache.exists());
    }
}

native_test! {
    fn native_drain_reserves_the_cache_until_cleanup_then_runs_one_reselection() {
        check_reselection(false);
    }
}
native_test! {
    fn withdrawal_after_encoder_exit_keeps_key_until_file_is_removed() {
        check_reselection(true);
    }
}

native_test! {
    fn switching_again_cancels_a_preview_waiting_after_its_first_native_window() {
        let service = Service::new(&["serve"]);
        let a = service.job("a.avif");
        let b = service.job("b.avif");
        let c = service.job("c.avif");
        let release = service.pause(&a, false, 1);
        service.submit(&b, "12", 2);
        service.cancelled(&a);
        // A capture may have emitted its exit events while the encoder was gated.
        loop {
            let (key, event) = service.windows.recv_timeout(TIMEOUT).unwrap();
            if key == b.cache { assert_eq!(event, Window::Opened(0)); break; }
            assert_eq!(key, a.cache);
        }
        assert_quiet(&service.windows);
        service.submit(&c, "12", 3);
        service.window(&b, Window::Exited(0));
        service.window(&c, Window::Opened(0));
        service.cancelled(&b);
        assert_quiet(&service.windows);
        assert_eq!(service.temporary_outputs().len(), 1);
        drop(release);
        service.delivered(&c, "12", 3, None);
        let mut remaining: Vec<_> = service.windows.try_iter().filter_map(|(key, event)| {
            assert_eq!(key, c.cache);
            match event { Window::Opened(i) => Some(i), Window::Exited(_) => None }
        }).collect();
        remaining.sort_unstable();
        assert_eq!(remaining, [1, 2]);
        assert!(service.temporary_outputs().is_empty());
        assert!(!a.cache.exists() && !b.cache.exists());
    }
}

native_test! {
    fn permanent_cleanup_error_fails_waiters_until_the_old_path_disappears() {
        let service = Service::new(&["serve"]);
        let warm = service.job("cached.avif");
        service.submit(&warm, "56", 1);
        service.expect_render(&warm);
        service.delivered(&warm, "56", 1, None);
        service.discard_finished_windows(&warm);
        let a = service.job("a.avif");
        let b = service.job("b.avif");
        let (old, allow_remove) = service.obstruct_cleanup(&a, 1);
        service.submit(&a, "12", 2);
        service.submit(&b, "34", 1);
        service.expect_render(&b);
        service.window(&b, Window::Opened(0));
        drop(allow_remove);
        service.delivered(&b, "34", 1, Some(&old));
        service.delivered(&a, "12", 2, Some(&old));
        service.window(&b, Window::Exited(0));
        service.submit(&a, "12", 3);
        service.delivered(&a, "12", 3, Some(&old));
        let miss = service.job("miss.avif");
        service.submit(&miss, "34", 2);
        service.delivered(&miss, "34", 2, Some(&old));
        service.submit(&warm, "56", 2);
        assert_eq!(service.completion(&warm).outcome, ServiceJobOutcome::Reused);
        assert_eq!(request(&service.scheduler, &warm, "56", 2, false), "ready");
        assert_quiet(&service.rendered);
        assert!(old.is_dir());
        fs::remove_file(old.join("occupied")).unwrap();
        fs::remove_dir(old).unwrap();
        service.submit(&a, "12", 4);
        service.expect_render(&a);
        service.delivered(&a, "12", 4, None);
    }
}

native_test! {
    fn full_queue_evicts_an_unreserved_key_and_delivers_failed_to_the_fault_key_waiter() {
        let service = Service::new(&["serve"]);
        let a = service.job("fault.avif");
        let (old, allow_remove) = service.obstruct_cleanup(&a, 1);
        service.submit(&a, "12", 2);
        drop(allow_remove);
        service.delivered(&a, "12", 2, Some(&old));

        let active = service.job("active.avif");
        let (entered, resume) = service.pause_before_job(&active);
        service.submit(&active, "34", 1);
        entered.recv_timeout(TIMEOUT).unwrap();
        service.submit(&a, "12", 3); // Oldest queued key still owns its temporary file.
        let others: Vec<_> = (0..9).map(|i| {
            let job = service.job(&format!("queued-{i}.avif"));
            let sender = (100 + i).to_string();
            service.submit(&job, &sender, 1);
            (job, sender)
        }).collect();
        let status = |job, sender: &str, number| request(&service.scheduler, job, sender, number, false);
        let receipts: Vec<_> = others.iter().map(|(job, sender)| status(job, sender, 1)).collect();
        assert!(old.is_dir());
        assert_eq!(status(&active, "34", 1), "accepted");
        let other_slots = receipts.iter().filter(|status| *status == "accepted").count();
        assert_eq!(1 + 1 + other_slots, 10, "old temporary file, active job, and other accepted keys");
        assert_eq!(status(&a, "12", 3), "accepted");
        assert_eq!(receipts[0], "busy");
        drop(resume);
        service.delivered(&active, "34", 1, Some(&old));
        for (job, sender) in others.iter().skip(1).rev() {
            service.delivered(job, sender, 1, Some(&old));
        }
        service.delivered(&a, "12", 3, Some(&old));
        assert_quiet(&service.rendered);
    }
}

native_test! {
    fn removing_the_old_path_between_failed_deliveries_only_allows_a_fresh_request_to_render() {
        let relative = PathBuf::from(format!("gridthumb-relative-cache-{}", fastrand::u64(..)));
        let root = std::path::absolute(&relative).unwrap();
        fs::create_dir(&root).unwrap();
        let service = Service::in_directory(&["serve"], root);
        let mut a = service.job("old.avif");
        a.cache = relative.join("old.avif");
        let b = service.job("next.avif");
        let (old, allow_remove) = service.obstruct_cleanup(&a, 1);
        let (pause, entered, resume) = gate();
        service.after_delivery.lock().unwrap().insert(b.cache.clone(), pause);
        service.submit(&a, "12", 2);
        service.submit(&b, "34", 5);
        service.expect_render(&b);
        service.window(&b, Window::Opened(0));
        drop(allow_remove);
        service.delivered(&b, "34", 5, Some(&old));
        entered.recv_timeout(TIMEOUT).unwrap();
        // A watch receives this terminal receipt before the worker can
        // publish A's detailed event. Its original DDS key is still relative.
        let replay = receipt(&service.scheduler, &a, "12", 2, false);
        assert!(old.is_absolute() && a.cache.is_relative());
        assert_eq!(replay["status"], "failed");
        assert!(replay["error"].as_str().unwrap().contains(old.to_str().unwrap()));
        fs::remove_dir_all(&old).unwrap();

        let (fresh_started, allow_fresh) = service.pause_before_job(&a);
        service.submit(&a, "56", 7);
        assert_eq!(request(&service.scheduler, &a, "12", 2, false), "failed");
        drop(resume);
        service.delivered(&a, "12", 2, Some(&old));
        fresh_started.recv_timeout(TIMEOUT).unwrap();
        assert_quiet(&service.rendered);
        drop(allow_fresh);
        service.expect_render(&a);
        service.delivered(&a, "56", 7, None);
        service.cancel(&a, "12", 2);
        assert_eq!(request(&service.scheduler, &a, "12", 2, false), "failed");
        assert_quiet(&service.rendered);
    }
}

native_test! {
    fn slow_cache_checks_at_failure_and_recovery_leave_dds_responsive() {
        for recovering in [false, true] {
            let service = Service::new(&["serve"]);
            let warm = service.job("warm.avif");
            service.submit(&warm, "56", 1);
            service.expect_render(&warm);
            service.delivered(&warm, "56", 1, None);
            service.discard_finished_windows(&warm);

            let a = service.job("fault.avif");
            let b = service.job("active.avif");
            let (old, allow_remove) = service.obstruct_cleanup(&a, 1);
            service.submit(&a, "12", 2);
            let (slow_check, checking, finish_check) = gate();
            testing::CACHE_CHECKS.lock().unwrap().insert(warm.cache.clone(), slow_check);
            if recovering {
                drop(allow_remove);
                service.delivered(&a, "12", 2, Some(&old));
                let (entered, resume) = service.pause_before_job(&b);
                service.submit(&b, "34", 1);
                entered.recv_timeout(TIMEOUT).unwrap();
                service.submit(&warm, "56", 2);
                fs::remove_dir_all(&old).unwrap();
                // This admission freezes the previous generation while the
                // worker is still occupied. It must not read warm's cache.
                let scheduler = Arc::clone(&service.scheduler);
                let fresh = warm.clone();
                assert_eq!(while_check_is_paused(move || request(&scheduler, &fresh, "56", 3, true)), "accepted");
                drop(resume);
            } else {
                service.submit(&b, "34", 1);
                service.expect_render(&b);
                service.window(&b, Window::Opened(0));
                service.submit(&warm, "56", 2);
                drop(allow_remove);
            }
            checking.recv_timeout(TIMEOUT).unwrap();
            let scheduler = Arc::clone(&service.scheduler);
            let transient = service.job("transient.avif");
            let query = warm.clone();
            while_check_is_paused(move || {
                assert_eq!(request(&scheduler, &transient, "78", 9, false), "accepted");
                let body = serde_json::json!({"cache": transient.cache, "request_id": 9});
                submit_dds_message(&format!("{CANCEL_EVENT},0,78,{body}"), &scheduler).unwrap();
                assert_eq!(request(&scheduler, &transient, "78", 9, false), "cancelled");
                assert_eq!(request(&scheduler, &query, "56", if recovering { 3 } else { 2 }, recovering), "accepted");
            });
            drop(finish_check);
            service.delivered(&b, "34", 1, Some(&old));
            let reused = service.completion(&warm);
            assert_eq!(reused.outcome, ServiceJobOutcome::Reused);
            assert_eq!(reused.delivery_numbers, HashMap::from([("56".into(), 2)]));
            if recovering {
                service.expect_render(&warm);
                service.delivered(&warm, "56", 3, None);
            } else {
                service.delivered(&a, "12", 2, Some(&old));
                assert_eq!(request(&service.scheduler, &warm, "56", 2, false), "ready");
            }
        }
    }
}

native_test! {
    fn recovery_keeps_the_active_and_queued_requests_admitted_during_the_fault_failed() {
        let service = Service::new(&["serve"]);
        let a = service.job("fault.avif");
        let b = service.job("active.avif");
        let (old, allow_remove) = service.obstruct_cleanup(&a, 1);
        service.submit(&a, "12", 2);
        drop(allow_remove);
        service.delivered(&a, "12", 2, Some(&old));

        let (entered, resume) = service.pause_before_job(&b);
        service.submit(&b, "34", 11);
        entered.recv_timeout(TIMEOUT).unwrap();
        service.submit(&a, "12", 3);
        fs::remove_dir_all(&old).unwrap();
        let (fresh_started, allow_fresh) = service.pause_before_job(&b);
        service.submit(&b, "56", 23);
        drop(resume);
        service.delivered(&b, "34", 11, Some(&old));
        service.delivered(&a, "12", 3, Some(&old));
        fresh_started.recv_timeout(TIMEOUT).unwrap();
        assert_quiet(&service.rendered);
        drop(allow_fresh);
        service.expect_render(&b);
        service.delivered(&b, "56", 23, None);
        assert_eq!(request(&service.scheduler, &b, "34", 11, false), "failed");
    }
}

native_test! {
    fn closing_intake_during_a_probe_keeps_the_old_reservation_and_the_new_busy_receipt() {
        use crate::command::serve::wire::Phase;

        let service = Service::new(&["serve"]);
        let fault = service.job("fault.avif");
        let (old, release) = service.obstruct_cleanup(&fault, 1);
        service.submit(&fault, "12", 2);
        drop(release);
        service.delivered(&fault, "12", 2, Some(&old));

        let queue = &service.scheduler;
        queue.set_gates(true, true);
        let first = service.job("first.avif");
        let peer = service.job("peer.avif");
        let (probing, resume, _) = pause_probe(&old);
        let (tx, rx) = mpsc::sync_channel(1);
        receive(&delivery_line(&first, "56", 3, false), queue, &Replies(tx)).unwrap();
        probing.recv_timeout(TIMEOUT).unwrap();
        let snapshot = || queue.state.lock().unwrap().snapshot(1);
        assert_eq!(snapshot().jobs[0].phase, Phase::Probing);
        service.submit(&peer, "34", 1);
        queue.set_gates(true, false);
        assert_eq!(request(queue, &peer, "56", 4, false), "busy");
        queue.set_gates(true, true);
        assert_eq!(request(queue, &peer, "56", 4, false), "busy");
        queue.set_gates(true, false);
        assert_eq!(snapshot().jobs.len(), 2);
        fs::remove_dir_all(&old).unwrap();
        drop(resume);
        assert_eq!(next_reply(&rx, "56", "gridthumb-delivery")["status"], "accepted");
        service.delivered(&peer, "34", 1, Some(&old));
        assert_eq!(snapshot().jobs[0].phase, Phase::Queued);
        assert_quiet(&service.rendered);
        queue.set_gates(true, true);
        assert_eq!(request(queue, &peer, "56", 4, false), "busy");
        queue.set_gates(false, true);
        service.expect_render(&first);
        let result = service.completion(&first);
        assert_ready_delivery(&first, &result, "56", Some(3));
    }
}

native_test! {
    fn paused_recovery_probe_keeps_one_dds_stream_responsive() {
        use std::io::{BufReader, Write, pipe};

        let service = Service::new(&["serve"]);
        let fault = service.job("fault.avif");
        let (old, allow_remove) = service.obstruct_cleanup(&fault, 1);
        service.submit(&fault, "12", 2);
        drop(allow_remove);
        service.delivered(&fault, "12", 2, Some(&old));

        let (probing, resume_probe, _) = pause_probe(&old);
        let (reader, mut writer) = pipe().unwrap();
        let scheduler = Arc::clone(&service.scheduler);
        let (tx, rx) = mpsc::sync_channel(8);
        let reader = thread::spawn(move || read_dds_stream(BufReader::new(reader), &scheduler, &Replies(tx)));
        writeln!(writer, "{}", delivery_line(&fault, "12", 3, false)).unwrap();
        probing.recv_timeout(TIMEOUT).unwrap();

        let peer = service.job("peer.avif");
        let (entered, resume_worker) = service.pause_before_job(&peer);
        let line = delivery_line(&peer, "34", 11, false);
        writeln!(writer, "{line}").unwrap();
        let accepted = next_reply(&rx, "34", "gridthumb-delivery");
        assert_eq!(accepted["status"], "accepted");
        assert_eq!(accepted["request_id"], 11);
        entered.recv_timeout(TIMEOUT).unwrap();
        let cancel = serde_json::json!({"cache": peer.cache, "request_id": 11});
        writeln!(writer, "{CANCEL_EVENT},0,34,{cancel}").unwrap();
        writeln!(writer, "{line}").unwrap();
        let cancelled = next_reply(&rx, "34", "gridthumb-delivery");
        assert_eq!(cancelled["status"], "cancelled");
        assert_eq!(cancelled["request_id"], 11);
        writeln!(writer, "{PING_EVENT},0,34,{{\"token\":91}}").unwrap();
        assert_eq!(next_reply(&rx, "34", "gridthumb-service-ready")["token"], 91);

        fs::remove_dir_all(&old).unwrap();
        drop(resume_probe);
        let fresh = next_reply(&rx, "12", "gridthumb-delivery");
        assert_eq!(fresh["status"], "accepted");
        assert_eq!(fresh["request_id"], 3);
        drop(resume_worker);
        service.expect_render(&fault);
        service.delivered(&fault, "12", 3, None);
        assert_eq!(request(&service.scheduler, &peer, "34", 11, false), "cancelled");
        drop(writer);
        reader.join().unwrap();
    }
}

native_test! {
    fn same_key_reselection_during_a_probe_keeps_the_numbered_refresh() {
        let service = Service::new(&["serve"]);
        let warm = service.job("warm.avif");
        service.submit(&warm, "34", 1);
        service.expect_render(&warm);
        service.delivered(&warm, "34", 1, None);
        service.discard_finished_windows(&warm);
        let fault = service.job("fault.avif");
        let (old, release) = service.obstruct_cleanup(&fault, 1);
        service.submit(&fault, "12", 2);
        drop(release);
        service.delivered(&fault, "12", 2, Some(&old));

        let (probing, resume_probe, _) = pause_probe(&old);
        let (tx, rx) = mpsc::sync_channel(3);
        let replies = Replies(tx);
        let send = |number, refresh| {
            receive(&delivery_line(&warm, "34", number, refresh), &service.scheduler, &replies).unwrap();
        };
        send(17, true);
        probing.recv_timeout(TIMEOUT).unwrap();
        send(16, false);
        receive(&delivery_line(&fault, "34", 17, false), &service.scheduler, &replies).unwrap();
        for number in [16, 17] {
            let reply = next_reply(&rx, "34", "gridthumb-delivery");
            assert_eq!(reply["request_id"], number);
            assert_eq!(reply["status"], "cancelled");
        }
        send(17, true); // An exact retry waits for the original probe receipt.
        send(18, false);
        service.cancel(&warm, "34", 17);
        fs::remove_dir_all(&old).unwrap();
        drop(resume_probe);
        for (number, status) in [(17, "cancelled"), (18, "accepted")] {
            let reply = next_reply(&rx, "34", "gridthumb-delivery");
            assert_eq!(reply["request_id"], number);
            assert_eq!(reply["status"], status);
        }
        service.expect_render(&warm);
        service.delivered(&warm, "34", 18, None);
        assert_eq!(saved_receipts(&warm), serde_json::json!({"34":17}));
    }
}

native_test! {
    fn late_probe_for_an_earlier_failure_cannot_release_the_same_key_or_revive_a_withdrawal() {
        let service = Service::new(&["serve"]);
        let fault = service.job("same.avif");
        let (old, release) = service.obstruct_cleanup(&fault, 1);
        service.submit(&fault, "12", 2);
        drop(release);
        service.delivered(&fault, "12", 2, Some(&old));
        // Keep the handle that the cleanup thread passes back with its result.
        let original = Arc::clone(&service.scheduler.state.lock().unwrap().native_drain.as_ref().unwrap().failure);
        fs::remove_dir_all(&old).unwrap();
        let other = service.job("recovered.avif");
        service.submit(&other, "34", 1);
        service.expect_render(&other);
        service.delivered(&other, "34", 1, None);
        service.discard_finished_windows(&other);

        let (current, release) = service.obstruct_cleanup(&fault, 3);
        service.submit(&fault, "12", 4);
        drop(release);
        service.delivered(&fault, "12", 4, Some(&current));
        let (probing, resume_probe, _) = pause_probe(&current);
        let (tx, rx) = mpsc::sync_channel(2);
        receive(&delivery_line(&fault, "12", 5, false), &service.scheduler, &Replies(tx)).unwrap();
        probing.recv_timeout(TIMEOUT).unwrap();
        service.scheduler.finish_probe(&original, true);
        service.cancel(&fault, "12", 5);
        let reply = next_reply(&rx, "12", "gridthumb-delivery");
        assert_eq!(reply["request_id"], 5);
        assert_eq!(reply["status"], "cancelled");
        drop(resume_probe);

        service.submit(&fault, "56", 7);
        service.delivered(&fault, "56", 7, Some(&current));
        assert_eq!(request(&service.scheduler, &fault, "12", 5, false), "cancelled");
        assert_quiet(&service.rendered);
    }
}

fn check_shared_cache_withdrawal(batch: bool, request_id: Option<u64>) {
    let service = Service::new(&["serve"]);
    let warm = service.job("warm.avif");
    service.submit(&warm, "34", 1);
    service.expect_render(&warm);
    service.delivered(&warm, "34", 1, None);
    service.discard_finished_windows(&warm);

    let fault = service.job("fault.avif");
    let (old, allow_remove) = service.obstruct_cleanup(&fault, 1);
    // The active decoder waits for the old tail after its first window.
    // Both warm interests are queued when cleanup reports the failure.
    let active = service.job("active.avif");
    service.submit(&active, "12", 2);
    service.expect_render(&active);
    service.window(&active, Window::Opened(0));
    if batch {
        let body = serde_json::json!({"file": warm.file, "cache": warm.cache, "yazi_id": "34"});
        submit_dds_message(&format!("{REQUEST_EVENT},0,90,{body}"), &service.scheduler).unwrap();
    }
    service.submit(&warm, "34", 17);
    service.submit(&warm, "56", 42);
    let (checking, resume_check) = pause_cache_check(&warm);
    drop(allow_remove);
    service.delivered(&active, "12", 2, Some(&old));
    checking.recv_timeout(TIMEOUT).unwrap();
    service.cancel(&warm, "34", 16);
    assert_eq!(
        request(&service.scheduler, &warm, "34", 17, false),
        "accepted"
    );
    service.cancel(&warm, "34", request_id);
    assert_eq!(
        request(&service.scheduler, &warm, "34", 17, false),
        "cancelled"
    );
    assert_eq!(
        request(&service.scheduler, &warm, "56", 42, false),
        "accepted"
    );
    drop(resume_check);

    let result = service.completion(&warm);
    assert_eq!(result.outcome, ServiceJobOutcome::Reused);
    assert_eq!(result.delivery_numbers, HashMap::from([("56".into(), 42)]));
    let mut sent = Vec::new();
    notify_yazi(&warm, &result, |receiver, event, json| {
        sent.push((
            receiver.to_owned(),
            event.to_owned(),
            serde_json::from_str::<serde_json::Value>(json)?,
        ));
        Ok(())
    });
    let mut expected = vec![(
        "56".to_owned(),
        "gridthumb-avif-ready".to_owned(),
        serde_json::json!({
            "cache": warm.cache, "file": warm.file, "session": session(), "request_id": 42
        }),
    )];
    if batch {
        expected.push((
            "34".into(),
            "gridthumb-avif-ready".into(),
            serde_json::json!({
                "cache": warm.cache, "file": warm.file
            }),
        ));
    }
    sent.sort_by(|a, b| a.0.cmp(&b.0));
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(sent, expected);
    assert_eq!(
        request(&service.scheduler, &warm, "34", 17, false),
        "cancelled"
    );
    assert_eq!(request(&service.scheduler, &warm, "56", 42, false), "ready");
}

native_test! {
    fn withdrawing_one_number_during_shared_cache_validation_only_notifies_the_other() {
        check_shared_cache_withdrawal(false, Some(17));
    }
}

native_test! {
    fn a_batch_subscription_survives_the_same_receivers_numbered_withdrawal() {
        check_shared_cache_withdrawal(true, Some(17));
    }
}

native_test! {
    fn unnumbered_withdrawal_of_the_current_frozen_selection_still_notifies_its_peer() {
        check_shared_cache_withdrawal(false, None);
    }
}

fn check_probe_queue_order(full: bool) {
    let service = Service::new(&["serve"]);
    let fault = service.job("fault.avif");
    let (old, release) = service.obstruct_cleanup(&fault, 1);
    service.submit(&fault, "12", 2);
    drop(release);
    service.delivered(&fault, "12", 2, Some(&old));

    let active = service.job("active.avif");
    let (entered, resume_worker) = service.pause_before_job(&active);
    service.submit(&active, "34", 1);
    entered.recv_timeout(TIMEOUT).unwrap();

    let first = service.job("first.avif");
    let (probing, resume_probe, _) = pause_probe(&old);
    let (tx, rx) = mpsc::sync_channel(2);
    receive(
        &delivery_line(&first, "56", 3, false),
        &service.scheduler,
        &Replies(tx),
    )
    .unwrap();
    probing.recv_timeout(TIMEOUT).unwrap();
    // The active worker and the old temporary file account for two slots.
    let mut later: Vec<_> = (0..if full { 8 } else { 2 })
        .map(|i| {
            let job = service.job(&format!("later-{i}.avif"));
            let sender = (80 + i).to_string();
            service.submit(&job, &sender, 1);
            (job, sender)
        })
        .collect();
    if full {
        let reply = next_reply(&rx, "56", "gridthumb-delivery");
        assert_eq!(reply["request_id"], 3);
        assert_eq!(reply["status"], "busy");
        // Free a slot before the probe returns. Eviction must stay terminal.
        let (last, sender) = later.pop().unwrap();
        service.cancel(&last, &sender, 1);
        assert_eq!(
            request(&service.scheduler, &last, &sender, 1, false),
            "cancelled"
        );
    }
    drop(resume_probe);
    if !full {
        let reply = next_reply(&rx, "56", "gridthumb-delivery");
        assert_eq!(reply["request_id"], 3);
        assert_eq!(reply["status"], "accepted");
    }
    for (job, sender) in &later {
        assert_eq!(
            request(&service.scheduler, job, sender, 1, false),
            "accepted"
        );
    }
    drop(resume_worker);
    service.delivered(&active, "34", 1, Some(&old));
    for (job, sender) in later.iter().rev() {
        service.delivered(job, sender, 1, Some(&old));
    }
    if full {
        assert_eq!(request(&service.scheduler, &first, "56", 3, false), "busy");
    } else {
        service.delivered(&first, "56", 3, Some(&old));
    }
}

native_test! {
    fn later_dds_requests_execute_before_the_paused_probe_request() {
        check_probe_queue_order(false);
    }
}

native_test! {
    fn a_full_queue_evicts_the_older_probe_request() {
        check_probe_queue_order(true);
    }
}

native_test! {
    fn historical_numbered_replays_leave_a_pending_legacy_f5_to_render_after_recovery() {
        let service = Service::new(&["serve"]);
        let warm = service.job("warm.avif");
        service.submit(&warm, "34", 9);
        service.expect_render(&warm);
        service.delivered(&warm, "34", 9, None);
        service.discard_finished_windows(&warm);
        let fault = service.job("fault.avif");
        let (old, release) = service.obstruct_cleanup(&fault, 1);
        service.submit(&fault, "12", 2);
        drop(release);
        service.delivered(&fault, "12", 2, Some(&old));

        let (probing, resume_probe, _) = pause_probe(&old);
        let refresh = serde_json::json!({"file": warm.file, "cache": warm.cache, "latest": true, "refresh": true});
        submit_dds_message(&format!("{REQUEST_EVENT},0,34,{refresh}"), &service.scheduler).unwrap();
        probing.recv_timeout(TIMEOUT).unwrap();
        let (tx, rx) = mpsc::sync_channel(4);
        let replies = Replies(tx);
        for (job, number) in [(&warm, 9), (&fault, 9), (&warm, 8)] {
            receive(&delivery_line(job, "34", number, false), &service.scheduler, &replies).unwrap();
        }
        fs::remove_dir_all(&old).unwrap();
        drop(resume_probe);
        service.expect_render(&warm);
        let result = service.completion(&warm);
        assert_eq!(result.outcome, ServiceJobOutcome::Published);
        assert_eq!(result.subscribers, ["34"]);
        assert!(result.delivery_numbers.is_empty());
        for (number, status) in [(9, "ready"), (9, "cancelled"), (8, "cancelled")] {
            let reply = next_reply(&rx, "34", "gridthumb-delivery");
            assert_eq!(reply["request_id"], number);
            assert_eq!(reply["status"], status);
        }
        assert_quiet(&service.rendered);
    }
}

fn assert_ready_delivery(
    job: &Job,
    result: &ServiceCompletion,
    receiver: &str,
    number: Option<u64>,
) {
    let mut expected = serde_json::json!({"file": job.file, "cache": job.cache});
    if let Some(number) = number {
        expected["request_id"] = number.into();
        expected["session"] = session().into();
    }
    let mut sent = Vec::new();
    notify_yazi(job, result, |id, event, body| {
        sent.push((
            id.to_owned(),
            event.to_owned(),
            serde_json::from_str::<serde_json::Value>(body)?,
        ));
        Ok(())
    });
    assert_eq!(
        sent,
        [(
            receiver.to_owned(),
            "gridthumb-avif-ready".to_owned(),
            expected
        )]
    );
}

enum LegacyF5Scenario {
    CacheHitFirst,
    WithdrawAfterReplacingProbe,
    ReplayAfterDirectAdmission,
}

fn pause_hit_during_cleanup_failure(service: &Service, warm: &Job) -> (PathBuf, mpsc::Sender<()>) {
    let fault = service.job("fault.avif");
    let (old, release) = service.obstruct_cleanup(&fault, 1);
    service.submit(&fault, "12", 2);
    drop(release);
    service.delivered(&fault, "12", 2, Some(&old));

    let (checking, resume) = pause_cache_check(warm);
    service.submit(warm, "56", 16);
    checking.recv_timeout(TIMEOUT).unwrap();
    (old, resume)
}

fn check_legacy_f5_delivery(scenario: LegacyF5Scenario) {
    let service = Service::new(&["serve"]);
    let warm = service.job("warm.avif");
    service.submit(&warm, "56", 1);
    service.expect_render(&warm);
    service.delivered(&warm, "56", 1, None);
    service.discard_finished_windows(&warm);
    // A hard link keeps the original file identifiable even when a deterministic
    // re-encode produces identical bytes. Give its valid manifest a distinct mtime.
    let original = service.root.join("original.avif");
    fs::hard_link(&warm.cache, &original).unwrap();
    let old_time = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    fs::File::options()
        .write(true)
        .open(&original)
        .unwrap()
        .set_modified(old_time)
        .unwrap();
    publish_manifest(&warm, CaptureBackendPolicy::Auto).unwrap();
    let (old, resume_check) = pause_hit_during_cleanup_failure(&service, &warm);
    let (probing, resume_probe, applied) = pause_probe(&old);
    let direct_f5 = matches!(scenario, LegacyF5Scenario::ReplayAfterDirectAdmission);
    let last_number = if direct_f5 {
        legacy_refresh(&service.scheduler, &warm);
        probing.recv_timeout(TIMEOUT).unwrap();
        16
    } else {
        let (tx, rx) = mpsc::sync_channel(1);
        receive(
            &delivery_line(&warm, "56", 17, false),
            &service.scheduler,
            &Replies(tx),
        )
        .unwrap();
        probing.recv_timeout(TIMEOUT).unwrap();
        legacy_refresh(&service.scheduler, &warm);
        let cancelled = next_reply(&rx, "56", "gridthumb-delivery");
        assert_eq!(cancelled["request_id"], 17);
        assert_eq!(cancelled["status"], "cancelled");
        service.cancel(&warm, "56", 17);
        assert_eq!(
            request(&service.scheduler, &warm, "56", 17, false),
            "cancelled"
        );
        17
    };

    let (before_publish, publishing, resume_publish) = gate();
    service
        .hooks
        .lock()
        .unwrap()
        .entry(warm.cache.clone())
        .or_default()
        .before_publish = Some(before_publish);
    fs::remove_dir_all(&old).unwrap();
    if matches!(scenario, LegacyF5Scenario::CacheHitFirst) {
        drop(resume_check);
        let hit = service.completion(&warm);
        assert_eq!(hit.outcome, ServiceJobOutcome::Reused);
        assert_ready_delivery(&warm, &hit, "56", Some(16));
        drop(resume_probe);
    } else {
        drop(resume_probe);
        applied.recv_timeout(TIMEOUT).unwrap();
        // Recovery froze #16 and admitted the legacy F5. Withdraw #16
        // while its frozen validation is actually reading the warm cache.
        let (validating, finish_validation) = pause_cache_check(&warm);
        drop(resume_check);
        validating.recv_timeout(TIMEOUT).unwrap();
        if direct_f5 {
            service.submit(&warm, "56", 16);
        }
        service.cancel(&warm, "56", 16);
        assert_eq!(
            request(&service.scheduler, &warm, "56", 16, false),
            "cancelled"
        );
        drop(finish_validation);
    }
    service.expect_render(&warm);
    publishing.recv_timeout(TIMEOUT).unwrap();
    if direct_f5 {
        // A duplicate withdrawal after validation must leave the publishing F5 alone.
        service.cancel(&warm, "56", 16);
        assert_eq!(
            request(&service.scheduler, &warm, "56", 16, false),
            "cancelled"
        );
    }
    assert_quiet(&service.completed);
    let [staged]: [PathBuf; 1] = service.temporary_outputs().try_into().unwrap();
    let encoded = fs::read(&staged).unwrap();
    let encoded_time = fs::metadata(staged).unwrap().modified().unwrap();
    assert_ne!(encoded_time, old_time);
    drop(resume_publish);
    let fresh = service.completion(&warm);
    assert_eq!(fresh.outcome, ServiceJobOutcome::Published);
    let mut notifications = 0;
    notify_yazi(&warm, &fresh, |receiver, event, payload| {
        assert_eq!((receiver, event), ("56", "gridthumb-avif-ready"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(payload)?,
            serde_json::json!({"file": warm.file, "cache": warm.cache})
        );
        assert_eq!(fs::metadata(&original)?.modified()?, old_time);
        assert_eq!(fs::metadata(&warm.cache)?.modified()?, encoded_time);
        assert_eq!(fs::read(&warm.cache)?, encoded);
        let source = source_descriptor(&fs::metadata(&warm.file)?)?;
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(manifest_path(&warm.cache, &source))?)?;
        assert_eq!(manifest["output_size"], encoded.len() as u64);
        assert_eq!(
            manifest["output_modified_ns"],
            encoded_time
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
                .to_string()
        );
        assert!(crate::command::serve::cache_is_current(
            &warm,
            CaptureBackendPolicy::Auto
        ));
        notifications += 1;
        Ok(())
    });
    assert_eq!(notifications, 1);
    assert_eq!(
        request(&service.scheduler, &warm, "56", last_number, false),
        "cancelled"
    );
    assert_quiet(&service.rendered);
    assert_quiet(&service.completed);
}

native_test! {
    fn legacy_f5_replacing_a_probe_preserves_the_number_of_the_cache_hit() {
        check_legacy_f5_delivery(LegacyF5Scenario::CacheHitFirst);
    }
}

native_test! {
    fn withdrawing_the_frozen_cache_hit_after_legacy_f5_admission_only_delivers_the_refresh() {
        check_legacy_f5_delivery(LegacyF5Scenario::WithdrawAfterReplacingProbe);
    }
}

native_test! {
    fn direct_legacy_f5_preserves_the_frozen_delivery_for_replay_and_withdrawal() {
        check_legacy_f5_delivery(LegacyF5Scenario::ReplayAfterDirectAdmission);
    }
}

native_test! {
    fn withdrawing_legacy_f5_twice_preserves_the_frozen_numbered_cache_hit() {
        let service = Service::new(&["serve"]);
        let warm = service.job("warm.avif");
        service.submit(&warm, "56", 1);
        service.expect_render(&warm);
        service.delivered(&warm, "56", 1, None);
        service.discard_finished_windows(&warm);

        let (old, resume_check) = pause_hit_during_cleanup_failure(&service, &warm);
        let (probing, resume_probe, applied) = pause_probe(&old);
        legacy_refresh(&service.scheduler, &warm);
        probing.recv_timeout(TIMEOUT).unwrap();
        fs::remove_dir_all(&old).unwrap();
        drop(resume_probe);
        applied.recv_timeout(TIMEOUT).unwrap();
        let (validating, finish_validation) = pause_cache_check(&warm);
        drop(resume_check);
        validating.recv_timeout(TIMEOUT).unwrap();

        for _ in 0..2 {
            service.cancel(&warm, "56", None);
        }
        assert_eq!(request(&service.scheduler, &warm, "56", 16, false), "accepted");
        assert_quiet(&service.completed);
        drop(finish_validation);
        let hit = service.completion(&warm);
        assert_eq!(hit.outcome, ServiceJobOutcome::Reused);
        assert_ready_delivery(&warm, &hit, "56", Some(16));
        // A delayed copy after the hit must leave the replayable receipt intact too.
        service.cancel(&warm, "56", None);
        assert_eq!(request(&service.scheduler, &warm, "56", 16, false), "ready");
        assert_quiet(&service.rendered);
        assert_quiet(&service.completed);
    }
}

enum ProbeOrder {
    ProbeFirst,
    WorkerFirst { removed: bool },
}

fn check_batch_successor_order(order: ProbeOrder) {
    let remove_fault = matches!(order, ProbeOrder::WorkerFirst { removed: true });
    let service = Service::new(&["serve"]);
    let a = service.job("a.avif");
    let b = service.job("b.avif");
    let c = service.job("c.avif");
    for (job, number) in [(&a, 1), (&b, 2), (&c, 3)] {
        if remove_fault && job.cache == b.cache {
            continue; // The frozen B must still report its original cache miss.
        }
        service.submit(job, "90", number);
        service.expect_render(job);
        service.delivered(job, "90", number, None);
        service.discard_finished_windows(job);
    }
    let fault = service.job("fault.avif");
    let (old, release) = service.obstruct_cleanup(&fault, 1);
    service.submit(&fault, "12", 2);
    drop(release);
    service.delivered(&fault, "12", 2, Some(&old));

    let (started, resume_worker) = service.pause_before_job(&a);
    service.submit(&a, "34", 16);
    started.recv_timeout(TIMEOUT).unwrap();
    service.submit(&b, "56", 1);
    let (probing, resume_probe, applied) = pause_probe(&old);
    let batch = serde_json::json!({"cache": a.cache, "file": a.file});
    submit_dds_message(&format!("{REQUEST_EVENT},0,78,{batch}"), &service.scheduler).unwrap();
    probing.recv_timeout(TIMEOUT).unwrap();
    service.submit(&c, "90", 4);
    service.cancel(&a, "34", 16);
    assert_eq!(
        request(&service.scheduler, &a, "34", 16, false),
        "cancelled"
    );
    let (b_started, run_b) = service.pause_before_job(&b);
    let hold_c = remove_fault.then(|| {
        let (gate, delivered, resume) = gate();
        service
            .after_delivery
            .lock()
            .unwrap()
            .insert(c.cache.clone(), gate);
        (delivered, resume)
    });
    let finish_probe = || {
        if remove_fault {
            fs::remove_dir_all(&old).unwrap();
        }
        drop(resume_probe);
        applied.recv_timeout(TIMEOUT).unwrap();
    };
    if matches!(order, ProbeOrder::WorkerFirst { .. }) {
        drop(resume_worker);
        let completed = service.completion(&c);
        assert_ready_delivery(&c, &completed, "90", Some(4));
        if let Some((delivered, resume)) = hold_c {
            delivered.recv_timeout(TIMEOUT).unwrap();
            finish_probe();
            // A later selection may still run ahead of A. A fresh B must
            // wait until its old receipt has been settled against the old cache.
            service.submit(&c, "90", 5);
            service.submit(&b, "67", 2);
            drop(resume);
            let newer = service.completion(&c);
            assert_ready_delivery(&c, &newer, "90", Some(5));
        } else {
            assert_quiet(&b_started);
            finish_probe();
        }
    } else {
        finish_probe();
        drop(resume_worker);
        let completed = service.completion(&c);
        assert_ready_delivery(&c, &completed, "90", Some(4));
    }
    let successor = service.completion(&a);
    assert_eq!(successor.outcome, ServiceJobOutcome::Reused);
    assert_ready_delivery(&a, &successor, "78", None);
    if remove_fault {
        service.delivered(&b, "56", 1, Some(&old));
        b_started.recv_timeout(TIMEOUT).unwrap();
        drop(run_b);
        service.expect_render(&b);
        service.delivered(&b, "67", 2, None);
    } else {
        drop(run_b);
        let completed = service.completion(&b);
        assert_eq!(completed.outcome, ServiceJobOutcome::Reused);
        assert_ready_delivery(&b, &completed, "56", Some(1));
    }
    assert_quiet(&service.completed);
}

native_test! {
    fn batch_successor_keeps_its_arrival_order_when_the_active_subscriber_withdraws_during_probe() {
        check_batch_successor_order(ProbeOrder::ProbeFirst);
    }
}

native_test! {
    fn an_unresolved_batch_successor_allows_newer_work_and_holds_older_work() {
        for removed in [false, true] {
            check_batch_successor_order(ProbeOrder::WorkerFirst { removed });
        }
    }
}
