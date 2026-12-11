//! What the UI knows: the API's answers, as they came, at one moment. A snapshot is
//! read from a live `musterd` with GET requests only (the UI never writes), or from a
//! JSON file, so a screen can be drawn and reviewed without a server or a pane.

use jiff::Timestamp;
use muster::client::{Client, ClientError};
use muster_api::{
    DoctorReport, ProjectList, ProjectView, ServerStatus, TaskDetail, TaskList, TaskView,
};
use muster_core::{Status, TaskId};
use serde::{Deserialize, Serialize};

use crate::metrics::Scrape;

/// The snapshot file's shape version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SnapshotShape {
    /// The first shape.
    #[default]
    #[serde(rename = "muster-ui.snapshot/1")]
    V1,
}

/// The API's answers at one moment, and how fresh they are.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    /// `muster-ui.snapshot/1`.
    pub schema: SnapshotShape,
    /// When the UI last asked: the screens' "now".
    pub taken_at: Timestamp,
    /// When every read last succeeded; none if none ever has.
    pub answered_at: Option<Timestamp>,
    /// Why the last attempt failed, in words, when it did. The answers below are then
    /// those of `answered_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// `GET /v1/status`.
    pub status: Option<ServerStatus>,
    /// `GET /v1/projects`.
    pub projects: Vec<ProjectView>,
    /// `GET /v1/tasks`: every task.
    pub tasks: Vec<TaskView>,
    /// `GET /v1/ready`: the tasks the server's readiness rule finds ready.
    pub ready: Vec<TaskId>,
    /// `GET /v1/tasks/{id}?notes=true` for each claimed task and each task blocked on a
    /// person: their links and notes.
    pub details: Vec<TaskDetail>,
    /// `GET /v1/doctor`.
    pub doctor: Option<DoctorReport>,
    /// `GET /metrics`, as text.
    pub metrics: Option<String>,
    /// The vitals the UI sampled while it was open, oldest first: the only history
    /// there is until the API serves one (docs/ui/DESIGN.md, section 8, item 5).
    #[serde(default)]
    pub samples: Vec<VitalSample>,
}

/// The vitals at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VitalSample {
    /// When.
    pub at: Timestamp,
    /// p95 of `ready` and `show` at the server since its start, in milliseconds.
    pub read_p95_ms: Option<f64>,
    /// p95 of `claim` and `close` since the server's start, in milliseconds.
    pub write_p95_ms: Option<f64>,
    /// `musterd` and SurrealDB's working set as a share of their N9 limits, 0 to 1.
    pub memory: Option<f64>,
}

/// How many answers of a list the UI reads at most: past this the board is cut, and
/// the screens say so.
const READY_LIMIT: &str = "500";

impl Snapshot {
    /// A snapshot that has no answer yet, as of `now`.
    pub fn empty(now: Timestamp) -> Self {
        Self {
            schema: SnapshotShape::V1,
            taken_at: now,
            answered_at: None,
            failure: None,
            status: None,
            projects: Vec::new(),
            tasks: Vec::new(),
            ready: Vec::new(),
            details: Vec::new(),
            doctor: None,
            metrics: None,
            samples: Vec::new(),
        }
    }

    /// Reads everything the screens show from `client`, with GET requests only.
    /// `/metrics` is optional: a server that refuses it still gives a snapshot.
    ///
    /// # Errors
    /// The first read of `/v1` that fails.
    pub fn fetch(client: &Client, now: Timestamp) -> Result<Self, ClientError> {
        let status: ServerStatus = client.read("/status", &[])?;
        let projects: ProjectList = client.read("/projects", &[])?;
        let tasks: TaskList = client.read("/tasks", &[])?;
        let ready: TaskList = client.read("/ready", &[("limit", READY_LIMIT)])?;
        let doctor: DoctorReport = client.read("/doctor", &[])?;
        let mut details = Vec::new();
        for task in tasks.tasks.iter().filter(|t| watched(t)) {
            let path = format!("/tasks/{}", task.id);
            details.push(client.read::<TaskDetail>(&path, &[("notes", "true")])?);
        }
        let metrics = client.read_metrics().ok();
        let mut snapshot = Self {
            schema: SnapshotShape::V1,
            taken_at: now,
            answered_at: Some(now),
            failure: None,
            status: Some(status),
            projects: projects.projects,
            tasks: tasks.tasks,
            ready: ready.tasks.into_iter().map(|t| t.id).collect(),
            details,
            doctor: Some(doctor),
            metrics,
            samples: Vec::new(),
        };
        snapshot.samples.push(snapshot.sample());
        Ok(snapshot)
    }

    /// This snapshot after a failed attempt at `now`: the last answers, marked stale.
    #[must_use]
    pub fn failed(mut self, now: Timestamp, why: String) -> Self {
        self.taken_at = now;
        self.failure = Some(why);
        self
    }

    /// The next snapshot, keeping the samples taken so far (at most a day's worth at
    /// one a minute, the newest kept).
    #[must_use]
    pub fn followed_by(&self, mut next: Self) -> Self {
        let mut samples = self.samples.clone();
        samples.append(&mut next.samples);
        let keep = samples.len().saturating_sub(1440);
        next.samples = samples.split_off(keep);
        next
    }

    /// The vitals in this snapshot's `/metrics`.
    pub fn sample(&self) -> VitalSample {
        let scrape = self
            .metrics
            .as_deref()
            .map(Scrape::parse)
            .unwrap_or_default();
        let p95 = |commands: &[&str]| {
            scrape
                .quantile("muster_request_duration_seconds", "command", commands, 0.95)
                .map(|s| s * 1000.0)
        };
        let used = scrape.sum("muster_memory_working_set_bytes");
        let limit = scrape.sum("muster_memory_limit_bytes");
        VitalSample {
            at: self.taken_at,
            read_p95_ms: p95(&["ready", "show"]),
            write_p95_ms: p95(&["claim", "close"]),
            memory: used
                .zip(limit)
                .filter(|(_, l)| *l > 0.0)
                .map(|(u, l)| u / l),
        }
    }
}

/// Whether the screens need a task's notes and links: it is claimed, or it waits on a
/// person.
fn watched(task: &TaskView) -> bool {
    match task.status.known() {
        Some(Status::InProgress) => true,
        Some(Status::Blocked) => task
            .blocked
            .as_ref()
            .is_some_and(|b| b.on == muster_core::BlockedOn::Person),
        _ => false,
    }
}
