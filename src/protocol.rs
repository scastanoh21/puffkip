//! Only metadata crosses the socket. The client owns the command.
use crate::policy::Decision;
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    Settings(crate::settings::Command),
    Prevention(crate::prevention::Command),
    Learning(crate::learning::Command),
    Estimate {
        profile: crate::calibration::Profile,
        mode: crate::calibration::Mode,
    },
    Read {
        host: String,
        query: crate::integration::Query,
    },
    Bind {
        id: String,
        ticket: u64,
        pid: u32,
        external: bool,
        scoped: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope_unit: Option<String>,
    },
    MainExit {
        #[serde(default)]
        observation: Option<crate::calibration::Observation>,
        id: String,
        ticket: u64,
        code: i32,
        oom: Option<bool>,
    },
    Recover {
        id: String,
        ticket: u64,
        verified_stopped: bool,
    },
    Submit {
        #[serde(default)]
        warn_duplicates: bool,
        #[serde(default)]
        key: Option<[u8; 32]>,
        #[serde(default)]
        hint: Option<crate::learning::Hint>,
        #[serde(default)]
        attribution: Option<crate::integration::Attribution>,
        id: String,
        bytes: u64,
    },
    Confirm {
        id: String,
        ticket: u64,
    },
    Finish {
        id: String,
        ticket: u64,
        code: i32,
    },
    GroupMetrics {
        after: u64,
    },
    ProcessRoots,
    Status,
    Doctor,
    Plan {
        #[serde(default)]
        key: Option<[u8; 32]>,
        #[serde(default)]
        hint: Option<crate::learning::Hint>,
        bytes: u64,
    },
    Why {
        id: String,
    },
    Cancel {
        id: String,
    },
    /// Change admission only when the pinned queue is still idle.
    Maintenance {
        host: String,
        expected: bool,
        draining: bool,
    },
    Drain,
    Resume,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Phase {
    Queued,
    Running,
    Uncertain,
    Cancelled,
    Rejected,
    Finished(i32),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    /// Added to live reply copies only, never persisted with the stored job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplicate_of: Option<u64>,
    pub id: String,
    pub ticket: u64,
    pub bytes: u64,
    pub phase: Phase,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub host: String,
    pub result: Reply,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Reply {
    ProcessRoots(Vec<crate::identity::Identity>),
    Read(serde_json::Value),
    Reuse {
        parent: Job,
    },
    Queued(Job),
    Offer(Job),
    Permit(Job),
    Job {
        job: Job,
        decision: Option<Decision>,
    },
    Status {
        draining: bool,
        jobs: Vec<Job>,
        total: usize,
    },
    Doctor {
        degraded: bool,
        diagnostics: Vec<String>,
        available: Option<u64>,
    },
    Plan(Decision),
    Ok,
    Error(String),
}
