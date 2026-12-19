use super::{
    Job, MAX_JOBS, QueueState, Replies, Scheduler, Serve, ServiceJobOutcome, receive_yazi_requests,
    stop_dds_listener, subscribe,
    wire::{Phase, Request, Row, Snapshot},
};
use anyhow::{Context, ensure};
use std::{
    collections::VecDeque,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::Instant,
};

const HISTORY: usize = 20;

#[derive(Default)]
pub(super) struct Control {
    pub(super) paused: bool,
    pub(super) accepting: bool,
    stopping: bool,
    pub(super) error: Option<String>,
    #[cfg(all(windows, feature = "in-process-decode"))]
    pub(super) checking: Option<PathBuf>,
    completed: u64,
    failed: u64,
    recent: VecDeque<Row>,
}

pub(super) struct Running {
    pub(super) file: PathBuf,
    started: Instant,
}

impl Running {
    pub(super) fn new(job: &Job) -> Self {
        Self {
            file: job.file.clone(),
            started: Instant::now(),
        }
    }

    pub(super) fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }
}

impl Row {
    fn new(file: &Path, phase: Phase, elapsed_ms: Option<u64>) -> Self {
        Self {
            file: file.to_string_lossy().into_owned(),
            phase,
            elapsed_ms,
            detail: None,
        }
    }
}

impl Control {
    pub(super) fn record(
        &mut self,
        file: &Path,
        elapsed_ms: Option<u64>,
        outcome: &ServiceJobOutcome,
    ) {
        let phase = match outcome {
            ServiceJobOutcome::Published => Phase::Completed,
            ServiceJobOutcome::Reused => Phase::Cached,
            ServiceJobOutcome::Failed(_) => Phase::Failed,
            ServiceJobOutcome::Cancelled => Phase::Cancelled,
        };
        let mut row = Row::new(file, phase, elapsed_ms);
        match outcome {
            ServiceJobOutcome::Published | ServiceJobOutcome::Reused => self.completed += 1,
            ServiceJobOutcome::Failed(error) => {
                self.failed += 1;
                row.detail = Some(error.clone());
            }
            ServiceJobOutcome::Cancelled => {}
        }
        if self.recent.len() == HISTORY {
            self.recent.pop_back();
        }
        self.recent.push_front(row);
    }
}

impl QueueState {
    pub(super) fn stopping(&self) -> bool {
        self.control.as_ref().is_some_and(|c| c.stopping)
    }

    fn row(&self, cache: &Path) -> Option<Row> {
        #[cfg(all(windows, feature = "in-process-decode"))]
        let pending = self
            .native_drain
            .as_ref()
            .and_then(|native| native.pending.as_ref())
            .filter(|request| request.job.cache == cache);
        #[cfg(not(all(windows, feature = "in-process-decode")))]
        let pending: Option<&super::Admission> = None;
        if let Some(active) = self.active.get(cache) {
            let observed = active.observed.as_ref()?;
            let rerun = self.reruns.contains_key(cache);
            #[cfg(all(windows, feature = "in-process-decode"))]
            let rerun = rerun || pending.is_some_and(|request| request.reserves_successor);
            let phase = if rerun {
                Phase::Rerun
            } else if active.retired || active.run.is_cancelled() {
                Phase::Cancelling
            } else {
                Phase::Running
            };
            return Some(Row::new(&observed.file, phase, Some(observed.elapsed_ms())));
        }
        if let Some(request) = pending {
            return Some(Row::new(&request.job.file, Phase::Probing, None));
        }
        self.queued
            .get(cache)
            .map(|job| Row::new(&job.file, Phase::Queued, None))
    }

    pub(super) fn snapshot(&self, workers: usize) -> Snapshot {
        let control = self.control.as_ref().unwrap();
        let mut jobs = Vec::with_capacity(self.admission_order.len());
        #[cfg(all(windows, feature = "in-process-decode"))]
        if let Some(file) = &control.checking {
            jobs.push(Row::new(file, Phase::Probing, None));
        }
        jobs.extend(
            self.admission_order
                .iter()
                .rev()
                .filter_map(|cache| self.row(cache)),
        );
        Snapshot {
            paused: control.paused,
            accepting: control.accepting,
            listening: control.error.is_none(),
            error: control.error.clone(),
            workers,
            capacity: MAX_JOBS,
            jobs,
            recent: control.recent.iter().cloned().collect(),
            completed: control.completed,
            failed: control.failed,
        }
    }
}

impl Scheduler {
    pub(super) fn set_gates(&self, paused: bool, accepting: bool) {
        let mut state = self.state.lock().unwrap();
        let control = state.control.get_or_insert_with(Box::default);
        control.accepting = accepting;
        if control.paused && !paused {
            self.ready.notify_all();
        }
        control.paused = paused;
    }

    pub(super) fn stop(&self) {
        let mut state = self.state.lock().unwrap();
        let control = state.control.as_mut().unwrap();
        control.stopping = true;
        control.accepting = false;
        state.queued.clear();
        state.reruns.clear();
        state.previews.clear();
        state.subscribers.clear();
        #[cfg(all(windows, feature = "in-process-decode"))]
        if let Some(native) = &mut state.native_drain {
            native.pending = None;
            state.recovery_tasks.clear();
        }
        let interrupts: Vec<_> = state
            .active
            .values()
            .filter_map(|active| active.run.cancel())
            .collect();
        self.ready.notify_all();
        drop(state);
        for handle in interrupts {
            handle.interrupt();
        }
        stop_dds_listener();
    }

    #[cfg(all(windows, feature = "in-process-decode"))]
    pub(super) fn wait_for_native_cleanup(&self) {
        let mut state = self.state.lock().unwrap();
        while !state.active.is_empty() || state.native_drain.as_ref().is_some_and(|n| n.probing) {
            state = self.ready.wait(state).unwrap();
        }
    }
}

fn read_request(lines: &mut impl Iterator<Item = io::Result<String>>) -> anyhow::Result<Request> {
    match lines.next() {
        Some(line) => Ok(serde_json::from_str(&line?).context("Invalid desktop command")?),
        None => Ok(Request::Stop),
    }
}

pub(super) fn run(serve: &Serve, scheduler: &Arc<Scheduler>) -> anyhow::Result<()> {
    let mut lines = io::stdin().lock().lines();
    match read_request(&mut lines)? {
        Request::Set { paused, accepting } => scheduler.set_gates(paused, accepting),
        Request::Stop => return Ok(()),
        Request::State => anyhow::bail!("Expected initial gate settings"),
    }

    let mut workers = Vec::new();
    let mut listener = None;
    let result = (|| -> anyhow::Result<()> {
        let stdout = subscribe(&serve.ya, scheduler)?.context("DDS listener stopped")?;
        let (replies, sender) = Replies::start(&serve.ya, Some(Arc::clone(scheduler)))?;
        workers.push(sender);
        let count = usize::from(serve.jobs);
        for id in 1..=count {
            workers.push(serve.start_worker(scheduler, id)?);
        }
        let ya = serve.ya.clone();
        let queue = Arc::clone(scheduler);
        listener = Some(
            thread::Builder::new()
                .name("gridthumb-dds".into())
                .spawn(move || receive_yazi_requests(&queue, &ya, replies, stdout))?,
        );
        let mut output = io::stdout().lock();
        loop {
            let snapshot = scheduler.state.lock().unwrap().snapshot(count);
            serde_json::to_writer(&mut output, &snapshot)?;
            writeln!(output)?;
            output.flush()?;
            match read_request(&mut lines)? {
                Request::Set { paused, accepting } => scheduler.set_gates(paused, accepting),
                Request::State => {}
                Request::Stop => return Ok(()),
            }
        }
    })();

    scheduler.stop();
    let listener_result = listener.map(|handle| {
        handle.thread().unpark();
        handle
            .join()
            .map_err(|_| anyhow::anyhow!("DDS listener panicked"))?
    });
    let mut panicked = false;
    for worker in workers {
        panicked |= worker.join().is_err();
    }
    ensure!(!panicked, "DDS worker panicked");
    #[cfg(all(windows, feature = "in-process-decode"))]
    scheduler.wait_for_native_cleanup();
    listener_result.transpose()?;
    result
}
