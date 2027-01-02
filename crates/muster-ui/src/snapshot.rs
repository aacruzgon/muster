//! What the UI knows: the API's answers, as they came, at one moment. A snapshot is
//! read from a live `musterd` with GET requests only, or from a JSON file, so a screen can
//! be drawn and reviewed without a server or a pane. The one thing the UI writes, your own
//! read position, is followed here once the server has answered ([`ForYou::read_to`]).
//!
//! Most answers are read as the viewer (`<machine>:muster-ui`). Your push target and
//! your inbox are the caller's own, so they are read as you (`<machine>:human`), on every
//! poll, as passive reads (`Muster-Agent-Passive`, [`ForYou`]): the server doesn't record
//! them, so the view's polling doesn't make you look present.

use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use muster::client::{Client, ClientError};
use muster_api::{
    AgentList, DefinitionView, DoctorReport, HistoryView, InboxPage, MAX_TASKS, MachineList,
    NoticeView, ProcedureView, ProjectList, ProjectView, PushView, ServerStatus, TaskDetail,
    TaskList, TaskView,
};
use muster_core::doctor::MACHINES_HEARD_WITHIN;
use muster_core::{AgentId, ExitCode, NoticeNumber, ProjectKey, Revision, Status, TaskId};
use serde::{Deserialize, Serialize};

use crate::frontier::GraphRead;
use crate::metrics::Scrape;
use crate::roadmaps::Roadmaps;
use crate::runs;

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
    /// The definitions that the tasks' runs pinned, `GET
    /// /v1/projects/{key}/procedures/{name}?version=N`: the order of a run's steps, and what
    /// each waits for. A version never changes, so each is read once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub procedures: Vec<ProcedureView>,
    /// `GET /v1/tasks/{id}?notes=true` for each claimed task and each one that needs you
    /// ([`runs::needs_you`]): their links and notes.
    pub details: Vec<TaskDetail>,
    /// The tasks among those whose notes and links this poll didn't read, as they stayed
    /// busy, each with when the ones in `details` were read; none when `details` has none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub busy_notes: BTreeMap<TaskId, Option<Timestamp>>,
    /// `GET /v1/doctor`.
    pub doctor: Option<DoctorReport>,
    /// `GET /metrics`, as text.
    pub metrics: Option<String>,
    /// The vitals the UI sampled while it was open, oldest first: the only history
    /// there is until the API serves one (docs/ui/DESIGN.md, section 8, item 5).
    #[serde(default)]
    pub samples: Vec<VitalSample>,
    /// Your push target and inbox, as last read as you; none until they are read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub you: Option<ForYou>,
    /// `GET /v1/agents`: the agents Muster has recorded, not retired, with what each
    /// holds; none in a snapshot taken before the UI read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<Answer<AgentList>>,
    /// `GET /v1/machines` for the last [`MACHINES_SINCE`]: each machine's load, for the
    /// machines row under the vitals; none in a snapshot taken before the UI read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machines: Option<Answer<MachineList>>,
    /// The events of each task changed since your last look, for the debrief (03); none
    /// in a snapshot taken before the UI read them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<Answer<History>>,
    /// The tasks read in full (every note and event) for the detail screens (05, 06): the
    /// opened task, or an agent's claims and its record ([`crate::focus`]); none until
    /// one is opened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dossiers: Option<Dossiers>,
    /// The edges of the dependency graph (04), `GET /v1/projects/{key}/graph`
    /// ([`crate::frontier::read`]); none until the graph is opened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graph: Option<Answer<GraphRead>>,
    /// Each project's roadmap, `GET /v1/projects/{key}/roadmap` ([`crate::roadmaps`]); none
    /// until the Roadmap tab or the graph is opened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roadmaps: Option<Answer<Roadmaps>>,
}

/// The tasks read in full for a detail screen, `GET /v1/tasks/{id}?notes=true&events=true`
/// with every page followed, and what they were read for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dossiers {
    /// What they were read for.
    pub focus: crate::focus::Focus,
    /// When.
    pub at: Timestamp,
    /// Each task read, with all its notes and events.
    pub details: Vec<TaskDetail>,
    /// Why a read failed, when one did: the details read before it, or kept from the
    /// last read, are still here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// The tasks among them that have changed since they were read, as the failure left
    /// them, each with up to when what is kept was the whole of it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub as_of: BTreeMap<TaskId, Timestamp>,
}

impl Dossiers {
    /// Task `id` as read in full, when it was.
    pub fn task(&self, id: &TaskId) -> Option<&TaskDetail> {
        self.details.iter().find(|d| d.task.id == *id)
    }
}

/// What changed since your last look: every event of each task updated since then, read
/// with `GET /v1/tasks/{id}?events=true`, since `/v1` has no events by time yet
/// (docs/ui/DESIGN.md, section 8, item 4). A task whose revision hasn't moved is not read
/// again: its events are the last read's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct History {
    /// From when: your last look, or [`HISTORY_DEFAULT`] before the read when you have
    /// read nothing.
    pub since: Timestamp,
    /// The tasks read, the most recently changed first, at most [`HISTORY_TASKS`].
    pub tasks: Vec<TaskEvents>,
    /// How many more tasks changed since then than were read.
    #[serde(default)]
    pub not_read: usize,
    /// When this was read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_at: Option<Timestamp>,
}

/// One task's events, as of one revision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskEvents {
    /// The task.
    pub task: TaskId,
    /// Its revision when they were read.
    pub rev: Revision,
    /// Its events, oldest first.
    pub events: Vec<HistoryView>,
    /// When they were read, only when they are behind the task: its read stayed busy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of: Option<Timestamp>,
}

/// The most tasks the debrief reads the events of: one request each, the first time, so
/// a long absence doesn't stall a poll. The rest are counted.
pub const HISTORY_TASKS: usize = 60;

/// How far back the debrief reads when you have no read position: a day.
pub const HISTORY_DEFAULT: jiff::SignedDuration = jiff::SignedDuration::from_hours(24);

/// How far back the debrief reads at most, however long ago your last look was: the
/// change feed's 30 days.
pub const HISTORY_MOST: jiff::SignedDuration = jiff::SignedDuration::from_hours(24 * 30);

/// How far back the machines row reads: an hour of samples, one a minute.
pub const MACHINES_SINCE: jiff::SignedDuration = MACHINES_HEARD_WITHIN;

/// What the server holds for you, read as you (`<machine>:human`): `GET /v1/push` and
/// `GET /v1/inbox`. The client that reads them is passive, so the server doesn't record
/// you. Reading the inbox never moves its read position: only `POST /v1/inbox/read` does,
/// which the UI sends when you mark notices read, and never by itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForYou {
    /// Who "you" is: `<machine>:human`.
    pub agent: AgentId,
    /// When these were read.
    pub at: Timestamp,
    /// `GET /v1/push`: your push target.
    pub push: Answer<PushView>,
    /// `GET /v1/inbox`: the page after your read position, so every notice on it is
    /// unread.
    pub inbox: Answer<InboxPage>,
    /// The notice at your read position, the last you read, read with
    /// `GET /v1/inbox?after=<read - 1>`: its time anchors "since you left". None when you
    /// have read none, or it is gone (the reaper deletes notices after 30 days).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_read: Option<NoticeView>,
}

impl ForYou {
    /// Reads your push target and inbox from `client`, which reads as you, passively. A
    /// failure is kept beside the other answer, not raised: neither stops the view.
    pub fn fetch(client: &Client, now: Timestamp) -> Self {
        let inbox: Answer<InboxPage> = Answer::of(client.read("/inbox", &[]));
        let last_read = match &inbox {
            Answer::Answered(page) if page.read.get() > 0 => {
                let after = (page.read.get() - 1).to_string();
                client
                    .read::<InboxPage>("/inbox", &[("after", after.as_str())])
                    .ok()
                    .and_then(|p| p.notices.into_iter().next())
                    .filter(|n| n.number == page.read)
            }
            _ => None,
        };
        Self {
            agent: client.agent().clone(),
            at: now,
            push: Answer::of(client.read("/push", &[])),
            inbox,
            last_read,
        }
    }

    /// How many of the unread notices are `through` or older: what reading to it marks.
    pub fn unread_to(&self, through: NoticeNumber) -> usize {
        match &self.inbox {
            Answer::Answered(page) => page.notices.partition_point(|n| n.number <= through),
            _ => 0,
        }
    }

    /// Follows your read position to `read`, as the server answered it: the notices up to it
    /// are no longer unread. Returns how many those were. The position only moves forward,
    /// so an answer read before the move is brought up to it the same way.
    pub fn read_to(&mut self, read: NoticeNumber) -> usize {
        let Answer::Answered(page) = &self.inbox else {
            return 0;
        };
        if read <= page.read {
            return 0;
        }
        let unread = self.unread_to(read);
        let Answer::Answered(page) = &mut self.inbox else {
            return 0;
        };
        page.read = read;
        let gone: Vec<NoticeView> = page.notices.drain(..unread).collect();
        let count = gone.len();
        if let Some(last) = gone.into_iter().last() {
            self.last_read = Some(last);
        }
        count
    }

    /// The time of your last look: the notice at your read position, when it was read.
    pub fn last_look(&self) -> Option<Timestamp> {
        self.last_read.as_ref().map(|n| n.created_at)
    }
}

impl History {
    /// Reads the events of each task in `tasks` updated at or after `since`, the most
    /// recently changed first, at most [`HISTORY_TASKS`]; a task at the revision `previous`
    /// holds is taken from it, not read again. GET requests only.
    ///
    /// A read that stays busy keeps what the others read (GitHub #495): no more tasks are
    /// asked for, and each one left has the events `previous` holds, marked with when they
    /// were read ([`TaskEvents::as_of`]) and read again by the next poll, or is counted in
    /// [`History::not_read`].
    ///
    /// # Errors
    /// The first read that fails other than busy, and a busy one that leaves no task's
    /// events at all.
    pub fn fetch(
        client: &Client,
        tasks: &[TaskView],
        since: Timestamp,
        previous: Option<&Self>,
    ) -> Result<Self, ClientError> {
        let mut changed: Vec<&TaskView> = tasks.iter().filter(|t| t.updated_at >= since).collect();
        changed.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.id.cmp(&b.id)));
        let mut not_read = changed.len().saturating_sub(HISTORY_TASKS);
        let mut busy = None;
        let mut out = Vec::with_capacity(changed.len().min(HISTORY_TASKS));
        for t in changed.into_iter().take(HISTORY_TASKS) {
            let held = previous.and_then(|p| p.tasks.iter().find(|e| e.task == t.id));
            if let Some(kept) = held.filter(|e| e.rev == t.rev) {
                out.push(kept.clone());
                continue;
            }
            if busy.is_none() {
                match client.task_detail(&t.id, false, true) {
                    Ok(detail) => {
                        out.push(TaskEvents {
                            task: t.id.clone(),
                            rev: t.rev,
                            events: detail.events.unwrap_or_default(),
                            as_of: None,
                        });
                        continue;
                    }
                    Err(e) if is_busy(&e) => busy = Some(e),
                    Err(e) => return Err(e),
                }
            }
            // Its older revision stays with it, so the next poll reads it again.
            match held {
                Some(held) => out.push(TaskEvents {
                    as_of: held.as_of.or(previous.and_then(|p| p.read_at)),
                    ..held.clone()
                }),
                None => not_read += 1,
            }
        }
        match busy {
            Some(e) if out.is_empty() => Err(e),
            _ => Ok(Self {
                since,
                tasks: out,
                not_read,
                read_at: None,
            }),
        }
    }

    /// From when the debrief reads, as of `now`: your last look, no further back than
    /// [`HISTORY_MOST`], or [`HISTORY_DEFAULT`] when you have read nothing.
    pub fn since(you: Option<&ForYou>, now: Timestamp) -> Timestamp {
        let most = now.checked_sub(HISTORY_MOST).unwrap_or(Timestamp::MIN);
        you.and_then(ForYou::last_look).map_or_else(
            || now.checked_sub(HISTORY_DEFAULT).unwrap_or(Timestamp::MIN),
            |at| at.max(most),
        )
    }

    /// Reads the history of `snapshot` as of its time, keeping what `previous` read; a
    /// failure is kept as the answer, not raised.
    pub fn answer(client: &Client, snapshot: &Snapshot, previous: Option<&Self>) -> Answer<Self> {
        let since = Self::since(snapshot.you.as_ref(), snapshot.taken_at);
        let read = Self::fetch(client, &snapshot.tasks, since, previous);
        Answer::of(read.map(|history| Self {
            read_at: Some(snapshot.taken_at),
            ..history
        }))
    }
}

/// One answer read as you.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer<T> {
    /// The server answered.
    Answered(T),
    /// The server has no such route: it is older than the endpoint.
    TooOld,
    /// The read failed, in words.
    Failed(String),
}

impl<T> Answer<T> {
    /// The answer a read gave.
    pub fn of(read: Result<T, ClientError>) -> Self {
        match read {
            Ok(answer) => Self::Answered(answer),
            Err(e) if no_route(&e) => Self::TooOld,
            Err(ClientError::Server(problem)) => Self::Failed(problem.detail().to_owned()),
            Err(e) => Self::Failed(e.to_string()),
        }
    }
}

/// Whether `e` says the server had no turn for the read, even after the client sent it again.
fn is_busy(e: &ClientError) -> bool {
    e.exit_code() == ExitCode::Busy
}

/// Whether `e` is the router's own answer to a path or method it doesn't serve: an
/// older server's `404 no such route`, or its `422 method not allowed` for a path that
/// has other methods (`/v1/push` had `POST` before it had `GET`).
pub(crate) fn no_route(e: &ClientError) -> bool {
    match e {
        ClientError::Server(p) => matches!(p.detail(), "no such route" | "method not allowed"),
        ClientError::Status(404 | 405) => true,
        _ => false,
    }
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

/// The task text that ends the server's ready list, however few tasks it holds: `PAGE_BYTES` in
/// `musterd`'s routes (docs/cli-and-api.md, "Pages are cut by size").
const LIST_TEXT: usize = 4 << 20;

/// The text of `task` as the server counts it: `muster_core::Task::text_len`, in characters.
fn text_len(task: &TaskView) -> usize {
    let chars = |text: &str| text.chars().count();
    let all = |texts: &mut dyn Iterator<Item = &String>| texts.map(|t| chars(t)).sum::<usize>();
    let run = task.procedure.as_ref().map(|r| {
        let steps: Vec<_> = r.evidence.values().map(|e| &e.fields).collect();
        serde_json::to_string(&(&r.report, &r.start, steps)).unwrap_or_default()
    });
    let decisions = task.decisions.iter().map(|d| {
        chars(&d.question) + all(&mut d.options.iter()) + d.answer.as_deref().map_or(0, chars)
    });
    chars(task.title.as_str())
        + chars(&task.body)
        + all(&mut task.labels.iter())
        + all(&mut task.acceptance.iter())
        + all(&mut task.files.iter())
        + task.blocked.as_ref().map_or(0, |b| chars(&b.reason))
        + task.report.as_deref().map_or(0, chars)
        + run.as_deref().map_or(0, chars)
        + decisions.sum::<usize>()
}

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
            procedures: Vec::new(),
            details: Vec::new(),
            busy_notes: BTreeMap::new(),
            doctor: None,
            metrics: None,
            samples: Vec::new(),
            you: None,
            agents: None,
            machines: None,
            history: None,
            dossiers: None,
            graph: None,
            roadmaps: None,
        }
    }

    /// Reads everything the screens show from `client`, with GET requests only.
    /// `/metrics`, `/v1/agents` and `/v1/machines` are optional: a server that refuses
    /// one, or is too old for the agents or machines list, still gives a snapshot.
    ///
    /// A watched task whose notes stay busy doesn't discard the other reads (GitHub #495):
    /// no more are asked for in this poll, and each one left keeps the notes and links
    /// `previous` holds, if any, beside the task as just listed, and is named in
    /// [`Snapshot::busy_notes`].
    ///
    /// # Errors
    /// The first read of `/v1` that fails, other than a busy task's notes.
    pub fn fetch(client: &Client, now: Timestamp, previous: &Self) -> Result<Self, ClientError> {
        let status: ServerStatus = client.read("/status", &[])?;
        let projects: ProjectList = client.read("/projects", &[])?;
        let tasks = every_task(client)?;
        // `/v1/ready` has no second page: a ready task past the first is shown as waiting, and
        // the screens say that there may be some ([`Snapshot::ready_cut`]).
        let limit = MAX_TASKS.to_string();
        let limit = limit.as_str();
        let ready: TaskList = client.read("/ready", &[("limit", limit)])?;
        let doctor: DoctorReport = client.read("/doctor", &[])?;
        let mut details = Vec::new();
        let mut busy_notes = BTreeMap::new();
        let mut busy = false;
        for task in tasks.iter().filter(|t| watched(t)) {
            if !busy {
                match client.task_detail(&task.id, true, false) {
                    Ok(detail) => {
                        details.push(detail);
                        continue;
                    }
                    Err(e) if is_busy(&e) => busy = true,
                    Err(e) => return Err(e),
                }
            }
            let mut read_at = None;
            if let Some(held) = previous.details.iter().find(|d| d.task.id == task.id) {
                let mut held = held.clone();
                held.task = task.clone();
                details.push(held);
                // Still the poll that read them, however many busy ones followed it.
                read_at = previous
                    .busy_notes
                    .get(&task.id)
                    .copied()
                    .unwrap_or(previous.answered_at);
            }
            busy_notes.insert(task.id.clone(), read_at);
        }
        let procedures = definitions(client, &tasks, &previous.procedures);
        let metrics = client.read_metrics().ok();
        let agents = Answer::of(client.read("/agents", &[]));
        let since = now
            .checked_sub(MACHINES_SINCE)
            .unwrap_or(Timestamp::MIN)
            .to_string();
        let machines = Answer::of(client.read("/machines", &[("since", since.as_str())]));
        let mut snapshot = Self {
            schema: SnapshotShape::V1,
            taken_at: now,
            answered_at: Some(now),
            failure: None,
            status: Some(status),
            projects: projects.projects,
            tasks,
            ready: ready.tasks.into_iter().map(|t| t.id).collect(),
            procedures,
            details,
            busy_notes,
            doctor: Some(doctor),
            metrics,
            samples: Vec::new(),
            you: None,
            agents: Some(agents),
            machines: Some(machines),
            history: None,
            dossiers: None,
            graph: None,
            roadmaps: None,
        };
        snapshot.samples.push(snapshot.sample());
        Ok(snapshot)
    }

    /// Version `version` of `project`'s procedure `name`, when it was read.
    pub fn definition(
        &self,
        project: &ProjectKey,
        name: &str,
        version: u32,
    ) -> Option<&DefinitionView> {
        self.procedures
            .iter()
            .find(|p| p.version == version && p.name == name && p.project == *project)
            .map(|p| &p.definition)
    }

    /// The tasks that wait on no other as far as the server says: those it lists as ready, and
    /// those that aren't only because their run waits at a gate ([`runs::gate`]).
    pub fn unblocked(&self) -> Vec<TaskId> {
        let gated = self
            .tasks
            .iter()
            .filter(|t| t.status.known() == Some(&Status::Open) && runs::gate(self, t).is_some())
            .map(|t| t.id.clone());
        self.ready.iter().cloned().chain(gated).collect()
    }

    /// Whether the server's ready list may have been cut: it gives [`MAX_TASKS`] at most, ends
    /// with the task that takes it to 4 MiB of text, and says neither that there are more nor
    /// how many.
    pub fn ready_cut(&self) -> bool {
        if u32::try_from(self.ready.len()).is_ok_and(|n| n >= MAX_TASKS.get()) {
            return true;
        }
        let ready: BTreeSet<&TaskId> = self.ready.iter().collect();
        let listed = self.tasks.iter().filter(|t| ready.contains(&t.id));
        listed.map(text_len).sum::<usize>() >= LIST_TEXT
    }

    /// This snapshot after a failed attempt at `now`: the last answers, marked stale.
    #[must_use]
    pub fn failed(mut self, now: Timestamp, why: String) -> Self {
        self.taken_at = now;
        self.failure = Some(why);
        self
    }

    /// The next snapshot, keeping the samples taken so far (at most a day's worth at
    /// one a minute, the newest kept), and what was read as you when it read none.
    #[must_use]
    pub fn followed_by(&self, mut next: Self) -> Self {
        if next.you.is_none() {
            next.you.clone_from(&self.you);
        }
        if next.history.is_none() {
            next.history.clone_from(&self.history);
        }
        if next.dossiers.is_none() {
            next.dossiers.clone_from(&self.dossiers);
        }
        if next.graph.is_none() {
            next.graph.clone_from(&self.graph);
        }
        if next.roadmaps.is_none() {
            next.roadmaps.clone_from(&self.roadmaps);
        }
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

/// `GET /v1/tasks`: every task, every page followed.
///
/// # Errors
/// As [`Client::read`], for any of the pages.
pub(crate) fn every_task(client: &Client) -> Result<Vec<TaskView>, ClientError> {
    // The most a page holds, so the whole list takes the fewest requests.
    let limit = MAX_TASKS.to_string();
    let limit = limit.as_str();
    let mut list: TaskList = client.read("/tasks", &[("limit", limit)])?;
    let mut tasks = list.tasks;
    while let Some(after) = list.next.take() {
        let after = after.to_string();
        list = client.read("/tasks", &[("limit", limit), ("after", after.as_str())])?;
        tasks.append(&mut list.tasks);
    }
    Ok(tasks)
}

/// Whether the screens need a task's notes and links: it is claimed, or it needs you.
fn watched(task: &TaskView) -> bool {
    task.status.known() == Some(&Status::InProgress) || runs::needs_you(task)
}

/// The most definitions read in one poll: a request each, the first time. The live runs' come
/// first, and the rest follow with the next polls.
const DEFINITIONS: usize = 8;

/// The definitions that the runs of `tasks` pinned: those of `held`, and what is missing read
/// from `client`. One that can't be read is asked for again by the next poll, and the screens
/// say meanwhile that its steps aren't known, so it never costs the poll its other answers.
fn definitions(client: &Client, tasks: &[TaskView], held: &[ProcedureView]) -> Vec<ProcedureView> {
    let mut out = held.to_vec();
    let mut missing: Vec<(bool, &ProjectKey, &str, u32)> = tasks
        .iter()
        .filter_map(|t| {
            let run = t.procedure.as_ref()?;
            let project = &t.id.project;
            let known = held
                .iter()
                .any(|p| p.version == run.version && p.name == run.name && p.project == *project);
            let ended = runs::live(t).is_none();
            (!known).then_some((ended, project, run.name.as_str(), run.version))
        })
        .collect();
    missing.sort_unstable();
    let mut asked = BTreeSet::new();
    missing.retain(|(_, project, name, version)| asked.insert((*project, *name, *version)));
    for (_, project, name, version) in missing.into_iter().take(DEFINITIONS) {
        let path = format!("/projects/{project}/procedures/{name}");
        match client.read(&path, &[("version", version.to_string().as_str())]) {
            Ok(definition) => out.push(definition),
            // No turn for this one is none for the next.
            Err(e) if is_busy(&e) => break,
            Err(_) => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use muster::client::ClientError;
    use muster_api::{Problem, TaskView};
    use muster_core::{ExitCode, Task};
    use serde_json::json;

    use super::{Answer, text_len};

    fn problem(code: ExitCode, detail: &str) -> ClientError {
        ClientError::Server(Problem::new(code, detail).expect("a problem"))
    }

    /// Every text the server counts, in characters: a cut list is known by the same sum.
    #[test]
    fn a_tasks_text_is_counted_as_the_server_counts_it() {
        let t0 = "2026-11-24T00:00:00Z";
        let whole = json!({
            "id": "app-1", "title": "ñame", "body": "✓ ok", "kind": "task", "priority": 2,
            "status": "open", "labels": ["añb"], "acceptance": ["ç", "de"], "files": ["é.rs"],
            "claim": null, "last_claim": null, "claim_epoch": 0, "blocked": null,
            "defer_until": null, "outcome": null, "report": null, "rev": 1,
            "created_at": t0, "updated_at": t0,
            "procedure": {
                "name": "pr", "version": 1, "step": "ci", "since": t0, "round": 1,
                "rounds": {"build": 1, "ci": 1}, "heads": [], "start": {"pr": 5},
                "evidence": {"build": {"fields": {"n": "ñ"}, "by": "mac:a", "at": t0, "round": 1}},
                "report": "ñ \"ok\"", "authors": ["mac:a"], "breaches": 0
            },
            "decisions": [
                {"n": 1, "question": "ñ?!", "options": ["ab", "✓"], "to": "person",
                 "by": "mac:a", "at": t0, "answer": "sí"},
                {"n": 2, "question": "¿y?", "options": [], "to": "person", "by": "mac:a", "at": t0}
            ]
        });
        let with = |fields: serde_json::Value| {
            let mut task = whole.clone();
            for (key, value) in fields.as_object().expect("fields") {
                task[key] = value.clone();
            }
            task
        };
        let blocked = json!({"reason": "¿por qué?", "on": "person", "since": t0});
        for task in [
            whole.clone(),
            with(json!({"procedure": null, "decisions": []})),
            with(json!({"status": "blocked", "blocked": blocked})),
            with(json!({"status": "closed", "outcome": "done", "report": "añadido"})),
        ] {
            let task: Task = serde_json::from_value(task).expect("a task");
            let counted = u64::try_from(text_len(&TaskView::from(&task))).expect("a length");
            assert_eq!(counted, task.text_len(), "{task:?}");
        }
    }

    #[test]
    fn only_the_routers_own_refusal_means_too_old() {
        let of = |e: ClientError| Answer::<()>::of(Err(e));
        // An older server: no route at all, or the path without this method.
        assert_eq!(
            of(problem(ExitCode::NotFound, "no such route")),
            Answer::TooOld
        );
        assert_eq!(
            of(problem(ExitCode::BadInput, "method not allowed")),
            Answer::TooOld
        );
        assert_eq!(of(ClientError::Status(404)), Answer::TooOld);
        // Anything else is a failure, in the server's words.
        assert_eq!(
            of(problem(ExitCode::Unauthorized, "bad token")),
            Answer::Failed("bad token".to_owned())
        );
        assert!(matches!(of(ClientError::Status(503)), Answer::Failed(_)));
        assert_eq!(Answer::of(Ok(7)), Answer::Answered(7));
    }
}

#[cfg(test)]
mod audit {
    use jiff::Timestamp;

    use super::{Answer, ForYou, Snapshot};

    fn you(at: i64) -> ForYou {
        ForYou {
            agent: "mac:human".parse().expect("an agent"),
            at: Timestamp::from_second(at).expect("a time"),
            push: Answer::TooOld,
            inbox: Answer::TooOld,
            last_read: None,
        }
    }

    #[test]
    fn a_poll_keeps_what_was_read_as_you_until_it_is_read_again() {
        let at = |s| Timestamp::from_second(s).expect("a time");
        let mut first = Snapshot::empty(at(0));
        first.you = Some(you(0));
        // A poll reads nothing as you: what was read before stays shown.
        let polled = first.followed_by(Snapshot::empty(at(10)));
        assert_eq!(polled.you, Some(you(0)));
        // A read after `r` replaces it.
        let mut asked = Snapshot::empty(at(20));
        asked.you = Some(you(20));
        assert_eq!(polled.followed_by(asked).you, Some(you(20)));
    }
}
