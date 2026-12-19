use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "cmd")]
pub enum Request {
    State,
    Set { paused: bool, accepting: bool },
    Stop,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub paused: bool,
    pub accepting: bool,
    pub listening: bool,
    pub error: Option<String>,
    pub workers: usize,
    pub capacity: usize,
    pub jobs: Vec<Row>,
    pub recent: Vec<Row>,
    pub completed: u64,
    pub failed: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Row {
    pub file: String,
    pub phase: Phase,
    pub elapsed_ms: Option<u64>,
    pub detail: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Queued,
    Running,
    Probing,
    Cancelling,
    Rerun,
    Completed,
    Cached,
    Failed,
    Cancelled,
}
