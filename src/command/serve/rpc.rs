mod cache;
mod http;
mod source;
#[cfg(test)]
mod tests;

use super::{MAX_JOBS, PreviewInterrupts, PreviewRun};
use cache::{Artifact, MOTION, STILL};
use serde::Deserialize;
use serde_json::{Value, json};
use source::Source;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

pub(super) use http::run;

const JPEG: &str = STILL.mime;
const JPEG_REV: u64 = 2;
const MOTION_REV: u64 = 3;
const DWELL: Duration = Duration::from_millis(200);
const MAX_INTEGER: u64 = (1 << 53) - 1;
const MAX_PANES: usize = 1024;
const IDLE: Duration = Duration::from_secs(60);

#[derive(Debug, Deserialize, Eq, PartialEq)]
struct Selection {
    pane: String,
    ticket: String,
    seq: u64,
}

impl Selection {
    fn validate(&self) -> Result<(), Fault> {
        if self.seq > MAX_INTEGER || !valid_id(&self.pane) || !valid_id(&self.ticket) {
            return Err(Fault::Params);
        }
        Ok(())
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
struct Submit {
    #[serde(flatten)]
    selection: Selection,
    path: String,
    mode: String,
    formats: Vec<String>,
}

impl Submit {
    fn motion(&self) -> bool {
        self.mode == "auto" && self.formats.iter().any(|format| format == MOTION.mime)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Wait {
    ticket: String,
    after: u64,
    wait_ms: u64,
}

enum Change {
    Submit(Submit, Option<Source>),
    Cancel(Selection),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Task {
    Still,
    Auto,
    Upgrade,
}

enum Upgrade {
    AwaitReader,
    Due(Instant),
    Running,
}

enum Status {
    Queued,
    AwaitStill,
    Running,
    Preview(Artifact, Upgrade),
    Ready(Artifact),
    Failed(&'static str, u64),
}

struct Subscription {
    request: Submit,
    source: Option<Source>,
    priority: u64,
    status: Status,
}

impl Subscription {
    fn running(&self) -> bool {
        matches!(
            self.status,
            Status::Running | Status::Preview(_, Upgrade::Running)
        )
    }

    fn reply(&self) -> Value {
        let id = &self.request.selection;
        let mut result = json!({"ticket": id.ticket, "seq": id.seq});
        let (state, rev) = match &self.status {
            Status::Queued => ("queued", 0),
            Status::AwaitStill | Status::Running => ("running", 1),
            Status::Preview(artifact, _) | Status::Ready(artifact) => {
                result["artifact"] = json!({
                    "relativePath": artifact.relative_path(),
                    "width": artifact.width, "height": artifact.height, "format": artifact.profile.mime
                });
                result["cacheHit"] = json!(artifact.hit);
                (
                    "ready",
                    if artifact.profile == STILL {
                        JPEG_REV
                    } else {
                        MOTION_REV
                    },
                )
            }
            Status::Failed(reason, rev) => {
                result["reason"] = json!(reason);
                ("failed", *rev)
            }
        };
        result["state"] = json!(state);
        result["rev"] = json!(rev);
        result["final"] = json!(matches!(self.status, Status::Ready(_) | Status::Failed(..)));
        result
    }
}

#[derive(Debug)]
enum Fault {
    Params,
    Busy,
    Method,
}

struct State {
    highest_seq_by_pane: HashMap<String, u64>,
    live: HashMap<String, Subscription>,
    cancelled: VecDeque<Selection>,
    waiting: HashSet<String>,
    active: Option<(Source, Task, Arc<PreviewRun>)>,
    serial: u64,
    last_request: Instant,
    stopping: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            highest_seq_by_pane: HashMap::new(),
            live: HashMap::new(),
            cancelled: VecDeque::new(),
            waiting: HashSet::new(),
            active: None,
            serial: 0,
            last_request: Instant::now(),
            stopping: false,
        }
    }
}

impl State {
    fn remember_cancel(&mut self, id: Selection) {
        if self.cancelled.len() == MAX_PANES {
            self.cancelled.pop_front();
        }
        self.cancelled.push_back(id);
    }

    fn advance(&mut self, id: &Selection) -> Result<(), Fault> {
        if self.highest_seq_by_pane.len() >= MAX_PANES
            && !self.highest_seq_by_pane.contains_key(&id.pane)
        {
            return Err(Fault::Busy);
        }
        self.highest_seq_by_pane.insert(id.pane.clone(), id.seq);
        if let Some(old) = self.live.remove(&id.pane) {
            self.remember_cancel(old.request.selection);
        }
        Ok(())
    }

    fn cancel(&mut self, id: Selection) -> Result<Value, Fault> {
        id.validate()?;
        match self.highest_seq_by_pane.get(&id.pane) {
            Some(seq) if *seq > id.seq => {}
            Some(seq) if *seq == id.seq => {
                if self
                    .live
                    .get(&id.pane)
                    .is_some_and(|s| s.request.selection == id)
                {
                    self.advance(&id)?;
                }
            }
            _ => {
                self.advance(&id)?;
                self.remember_cancel(id);
            }
        }
        Ok(json!({"cancelled": true}))
    }

    fn submit(&mut self, request: Submit, source: Option<Source>) -> Result<Value, Fault> {
        let id = &request.selection;
        if let Some(previous) = self
            .live
            .values()
            .find(|s| s.request.selection.ticket == id.ticket)
        {
            return if previous.request == request {
                Ok(json!({"accepted": true}))
            } else {
                Err(Fault::Params)
            };
        }
        if self
            .highest_seq_by_pane
            .get(&id.pane)
            .is_some_and(|seq| *seq >= id.seq)
            || self.cancelled.iter().any(|old| old.ticket == id.ticket)
        {
            return Err(Fault::Params);
        }
        self.advance(id)?;
        let status = if let Some(key) = &source {
            if self.active.as_ref().is_some_and(|(active, task, run)| {
                active == key && !run.is_cancelled() && *task != Task::Upgrade
            }) {
                Status::Running
            } else {
                let jobs: HashSet<_> = self
                    .live
                    .values()
                    .filter(|s| !matches!(s.status, Status::Ready(_) | Status::Failed(..)))
                    .filter_map(|s| s.source.as_ref())
                    .chain(self.active.as_ref().map(|(source, _, _)| source))
                    .collect();
                if !jobs.contains(key) && jobs.len() >= MAX_JOBS {
                    return Err(Fault::Busy);
                }
                Status::Queued
            }
        } else {
            Status::Failed("unsupported", JPEG_REV)
        };
        self.serial += 1;
        self.live.insert(
            id.pane.clone(),
            Subscription {
                request,
                source,
                status,
                priority: self.serial,
            },
        );
        Ok(json!({"accepted": true}))
    }

    fn lookup(&self, ticket: &str) -> Result<Value, Fault> {
        if let Some(s) = self
            .live
            .values()
            .find(|s| s.request.selection.ticket == ticket)
        {
            return Ok(s.reply());
        }
        let old = self
            .cancelled
            .iter()
            .find(|s| s.ticket == ticket)
            .ok_or(Fault::Params)?;
        Ok(json!({"ticket":ticket,"seq":old.seq,"rev":4,"state":"cancelled","final":true}))
    }

    fn interrupt_orphan(&self) -> Option<PreviewInterrupts> {
        let (_, _, run) = self.active.as_ref()?;
        if self.stopping || !self.live.values().any(Subscription::running) {
            return run.cancel();
        }
        None
    }

    fn acknowledge(&mut self, ticket: &str) {
        if let Some(s) = self
            .live
            .values_mut()
            .find(|s| s.request.selection.ticket == ticket)
            && let Status::Preview(_, upgrade @ Upgrade::AwaitReader) = &mut s.status
        {
            *upgrade = if self.active.as_ref().is_some_and(|(source, task, run)| {
                *task == Task::Upgrade && s.source.as_ref() == Some(source) && !run.is_cancelled()
            }) {
                Upgrade::Running
            } else {
                Upgrade::Due(Instant::now() + DWELL)
            };
        }
    }

    fn next(&mut self) -> Option<(Source, Task, Arc<PreviewRun>)> {
        let now = Instant::now();
        let selected = self
            .live
            .values()
            .filter(|s| {
                matches!(s.status, Status::Queued | Status::AwaitStill)
                    || matches!(s.status, Status::Preview(_, Upgrade::Due(at)) if at <= now)
            })
            .max_by_key(|s| s.priority)?;
        let key = selected.source.clone()?;
        let mut task = if matches!(selected.status, Status::Preview(..)) {
            Task::Upgrade
        } else {
            Task::Still
        };
        for s in self.live.values_mut() {
            if s.source.as_ref() != Some(&key) {
                continue;
            }
            match &mut s.status {
                Status::Queued | Status::AwaitStill if task != Task::Upgrade => {
                    if s.request.motion() {
                        task = Task::Auto;
                    }
                    s.status = Status::Running;
                }
                Status::Preview(_, upgrade @ Upgrade::Due(_)) if task == Task::Upgrade => {
                    *upgrade = Upgrade::Running;
                }
                _ => {}
            }
        }
        let run = Arc::new(PreviewRun::for_service());
        self.active = Some((key.clone(), task, run.clone()));
        Some((key, task, run))
    }

    fn finish(&mut self, result: Result<Artifact, &'static str>) {
        self.active = None;
        self.last_request = Instant::now();
        for s in self.live.values_mut() {
            if s.running() {
                s.status = match &result {
                    Ok(artifact) if artifact.profile == STILL && s.request.motion() => {
                        Status::Preview(artifact.clone(), Upgrade::AwaitReader)
                    }
                    Ok(artifact) if artifact.profile == MOTION && !s.request.motion() => {
                        Status::AwaitStill
                    }
                    Ok(artifact) => Status::Ready(artifact.clone()),
                    Err(reason) if matches!(s.status, Status::Preview(..)) => {
                        Status::Failed(reason, MOTION_REV)
                    }
                    Err(reason) => Status::Failed(reason, JPEG_REV),
                };
            }
        }
    }
}

#[derive(Default)]
struct Session {
    state: Mutex<State>,
    changed: Condvar,
}

impl Session {
    fn call(&self, method: &str, params: Value) -> Result<Value, Fault> {
        let parse = |_| Fault::Params;
        let update = match method {
            "capabilities" if params["protocolMajor"].as_u64() == Some(1) => {
                self.state.lock().unwrap().last_request = Instant::now();
                return Ok(
                    json!({"protocolMajor":1, "version":env!("CARGO_PKG_VERSION"), "formats":[JPEG, MOTION.mime]}),
                );
            }
            "capabilities" => return Err(Fault::Params),
            "preview.wait" => return self.wait(serde_json::from_value(params).map_err(parse)?),
            "preview.submit" => {
                let request: Submit = serde_json::from_value(params).map_err(parse)?;
                request.selection.validate()?;
                if !matches!(request.mode.as_str(), "static" | "auto")
                    || request.path.is_empty()
                    || !request.formats.iter().any(|f| f == JPEG)
                {
                    return Err(Fault::Params);
                }
                let source = Source::read(request.path.as_ref()).ok();
                Change::Submit(request, source)
            }
            "preview.cancel" => Change::Cancel(serde_json::from_value(params).map_err(parse)?),
            _ => return Err(Fault::Method),
        };
        let mut state = self.state.lock().unwrap();
        if state.stopping {
            return Err(Fault::Busy);
        }
        state.last_request = Instant::now();
        let reply = match update {
            Change::Submit(request, source) => state.submit(request, source),
            Change::Cancel(selection) => state.cancel(selection),
        };
        let interrupt = state.interrupt_orphan();
        drop(state);
        self.changed.notify_all();
        if let Some(interrupt) = interrupt {
            interrupt.interrupt();
        }
        reply
    }

    fn wait(&self, wait: Wait) -> Result<Value, Fault> {
        let mut state = self.state.lock().unwrap();
        if wait.after > MAX_INTEGER
            || !valid_id(&wait.ticket)
            || !state.waiting.insert(wait.ticket.clone())
        {
            return Err(Fault::Params);
        }
        state.last_request = Instant::now();
        if wait.after == JPEG_REV {
            state.acknowledge(&wait.ticket);
            self.changed.notify_all();
        }
        let deadline = Instant::now() + Duration::from_millis(wait.wait_ms.min(1000));
        let result = loop {
            let result = state.lookup(&wait.ticket);
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero()
                || state.stopping
                || !matches!(&result, Ok(r) if r["final"] == false && r["rev"] == wait.after)
            {
                break result;
            }
            state = self.changed.wait_timeout(state, remaining).unwrap().0;
        };
        state.waiting.remove(&wait.ticket);
        result
    }

    fn worker(&self, mut cache: cache::Cache) {
        loop {
            let mut state = self.state.lock().unwrap();
            let (source, task, run) = loop {
                if state.stopping {
                    return;
                }
                if let Some(job) = state.next() {
                    break job;
                }
                let due = state
                    .live
                    .values()
                    .filter_map(|s| match s.status {
                        Status::Preview(_, Upgrade::Due(at)) => Some(at),
                        _ => None,
                    })
                    .min();
                state = if let Some(at) = due {
                    self.changed
                        .wait_timeout(state, at.saturating_duration_since(Instant::now()))
                        .unwrap()
                        .0
                } else {
                    self.changed.wait(state).unwrap()
                };
            };
            let pinned: HashSet<_> = state
                .live
                .values()
                .filter_map(|s| match &s.status {
                    Status::Preview(artifact, _) | Status::Ready(artifact) => {
                        Some(artifact.key.clone())
                    }
                    _ => None,
                })
                .collect();
            drop(state);
            self.changed.notify_all();
            let result = cache.render(&source, task, &run, &pinned);
            self.state.lock().unwrap().finish(result);
            self.changed.notify_all();
        }
    }

    fn idle(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.active.is_none()
            && state.last_request.elapsed() >= IDLE
            && !state
                .live
                .values()
                .any(|s| matches!(s.status, Status::Queued | Status::AwaitStill))
    }

    fn stop(&self) {
        let mut state = self.state.lock().unwrap();
        state.stopping = true;
        let interrupt = state.interrupt_orphan();
        drop(state);
        self.changed.notify_all();
        if let Some(interrupt) = interrupt {
            interrupt.interrupt();
        }
    }
}
