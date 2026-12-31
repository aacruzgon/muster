//! Tasks (docs/data-model.md) and the invariants that tie their fields together.

use core::fmt;
use std::collections::BTreeSet;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::ids::{AgentId, ClaimEpoch, ClaimToken, TaskId};
use crate::lease::Lease;
use crate::roadmap::Rank;

/// What sort of work a task is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TaskKind {
    /// Ordinary work.
    #[default]
    Task,
    /// Something broken.
    Bug,
    /// A parent of subtasks.
    Epic,
    /// Upkeep with no user-visible change.
    Chore,
    /// A question to answer.
    Question,
}

/// How urgent a task is, from 0 (urgent) to 4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct Priority(u8);

impl Priority {
    /// The most urgent priority.
    pub const URGENT: Self = Self(0);
    /// The priority a task gets when none is given.
    pub const DEFAULT: Self = Self(2);
    /// The least urgent priority.
    pub const LOWEST: Self = Self(4);

    /// The priority as a number from 0 to 4.
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl Default for Priority {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// A priority outside 0 to 4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("priority {0} is outside 0 to 4")]
pub struct PriorityOutOfRange(pub u8);

impl TryFrom<u8> for Priority {
    type Error = PriorityOutOfRange;
    fn try_from(n: u8) -> Result<Self, PriorityOutOfRange> {
        if n <= Self::LOWEST.0 {
            Ok(Self(n))
        } else {
            Err(PriorityOutOfRange(n))
        }
    }
}

impl From<Priority> for u8 {
    fn from(p: Priority) -> Self {
        p.0
    }
}

/// A task's status (docs/lifecycle.md). Readiness isn't a status: it is computed
/// ([`crate::assess`]).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Waiting for an agent; ready when every blocker is closed and it isn't deferred.
    #[default]
    Open,
    /// Claimed by an agent, which holds a lease.
    InProgress,
    /// Waiting on something Muster can't see: a person, a review, an outside service.
    Blocked,
    /// Finished, with an outcome.
    Closed,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Open => "open",
            Self::InProgress => "in_progress",
            Self::Blocked => "blocked",
            Self::Closed => "closed",
        })
    }
}

impl Status {
    /// Whether a task in this status holds a claim. Only `in_progress` does.
    pub const fn holds_claim(self) -> bool {
        matches!(self, Self::InProgress)
    }

    /// Whether a blocker in this status still blocks its dependants. Only `closed`
    /// clears a blocker, whatever the outcome.
    pub const fn is_blocking(self) -> bool {
        !matches!(self, Self::Closed)
    }
}

/// How a task was closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Outcome {
    /// The work was done.
    Done,
    /// It won't be done.
    Wontfix,
    /// Another task covers it; a `duplicates` edge points there.
    Duplicate,
    /// A later task replaced it.
    Superseded,
}

impl Outcome {
    /// Whether a task can be closed this way without a claim (docs/lifecycle.md):
    /// every outcome except `done`.
    pub const fn closes_without_claim(self) -> bool {
        !matches!(self, Self::Done)
    }
}

/// What a blocked task waits on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum BlockedOn {
    /// A person's answer or action.
    Person,
    /// A task Muster doesn't track, such as an issue in another tracker. A Muster
    /// task is waited on with a `blocks` edge instead.
    Task,
    /// Anything outside: a review, a service, hardware.
    External,
}

/// Why and since when a task is blocked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blocked {
    /// The reason, in the blocker's words.
    pub reason: String,
    /// What it waits on.
    pub on: BlockedOn,
    /// When it was blocked.
    pub since: Timestamp,
}

/// A live claim: who holds the task, with which token and epoch, until when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    /// The holder.
    pub agent: AgentId,
    /// The secret the holder presents to renew, release or close.
    pub token: ClaimToken,
    /// The task's claim epoch when this claim was made.
    pub epoch: ClaimEpoch,
    /// When the claim was taken or last revived. A revive sets it to the revive's
    /// `now`: [`LastClaim`] doesn't keep the original time, so no store could restore
    /// it.
    pub claimed_at: Timestamp,
    /// When the lease runs out unless renewed.
    pub lease_until: Timestamp,
    /// How long the lease the claim last got is: the length asked for, or the server's
    /// default, by the claim, or by the renewal or revival that last extended it. A claim
    /// written before the length was recorded has none until it is next renewed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<Lease>,
}

impl Claim {
    /// Whether the lease has run out at `now`. A lease is live up to, but not at,
    /// `lease_until`.
    pub fn is_expired(&self, now: Timestamp) -> bool {
        now >= self.lease_until
    }
}

/// How a claim ended. Only an expired claim can be revived by its holder; a
/// released one is dead (ADR 0003).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimEnd {
    /// The lease ran out: the reaper ended it, or a new claim took it over.
    Expired,
    /// The claim was given up: released, closed or blocked by its holder, or ended
    /// by `--force`.
    Released,
}

/// The claim a task had before it ended, kept so the old holder of an expired lease
/// can renew if nobody claimed the task since (ADR 0003), and so a released token is
/// recognised as dead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastClaim {
    /// The former holder.
    pub agent: AgentId,
    /// The former holder's token.
    pub token: ClaimToken,
    /// The epoch of that claim.
    pub epoch: ClaimEpoch,
    /// How it ended.
    pub ended: ClaimEnd,
}

impl LastClaim {
    /// The record a claim leaves behind when it ends.
    pub fn of(claim: &Claim, ended: ClaimEnd) -> Self {
        Self {
            agent: claim.agent.clone(),
            token: claim.token.clone(),
            epoch: claim.epoch,
            ended,
        }
    }
}

/// How a task was closed, and the closing report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Closure {
    /// The outcome.
    pub outcome: Outcome,
    /// The closing report.
    pub report: Option<String>,
}

/// A task's status with the data that status carries, so a status and its data
/// can't disagree (rule 6): only `in_progress` has a claim, only `blocked` a reason,
/// only `closed` an outcome.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TaskState {
    /// Waiting for an agent.
    #[default]
    Open,
    /// Claimed, under this lease.
    InProgress(Claim),
    /// Waiting on something Muster can't see.
    Blocked(Blocked),
    /// Finished.
    Closed(Closure),
}

impl TaskState {
    /// The status alone.
    pub const fn status(&self) -> Status {
        match self {
            Self::Open => Status::Open,
            Self::InProgress(_) => Status::InProgress,
            Self::Blocked(_) => Status::Blocked,
            Self::Closed(_) => Status::Closed,
        }
    }

    /// The live claim, if the task is in progress.
    pub const fn claim(&self) -> Option<&Claim> {
        match self {
            Self::InProgress(c) => Some(c),
            _ => None,
        }
    }

    /// The reason, if the task is blocked.
    pub const fn blocked(&self) -> Option<&Blocked> {
        match self {
            Self::Blocked(b) => Some(b),
            _ => None,
        }
    }

    /// The outcome and report, if the task is closed.
    pub const fn closure(&self) -> Option<&Closure> {
        match self {
            Self::Closed(c) => Some(c),
            _ => None,
        }
    }
}

/// A task's title: 1 to 200 characters.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Title(String);

/// A title that is empty or longer than 200 characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TitleError {
    /// The title is empty or only whitespace.
    #[error("title is empty")]
    Empty,
    /// The title is longer than 200 characters.
    #[error("title is longer than 200 characters")]
    TooLong,
}

impl Title {
    /// The longest title allowed, in characters.
    pub const MAX_CHARS: usize = 200;

    /// Validates a title.
    ///
    /// # Errors
    /// When the title is empty or too long.
    pub fn new(s: impl Into<String>) -> Result<Self, TitleError> {
        let s = s.into();
        if s.trim().is_empty() {
            return Err(TitleError::Empty);
        }
        if s.chars().count() > Self::MAX_CHARS {
            return Err(TitleError::TooLong);
        }
        Ok(Self(s))
    }

    /// The title's text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Title {
    type Error = TitleError;
    fn try_from(s: String) -> Result<Self, TitleError> {
        Self::new(s)
    }
}

impl From<Title> for String {
    fn from(t: Title) -> Self {
        t.0
    }
}

/// A task record's revision, bumped by every write. Writing it is what makes
/// conflicting transactions conflict (docs/concurrency.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Revision(u32);

impl Revision {
    /// A new task's revision.
    pub const FIRST: Self = Self(1);

    /// The next revision, or `None` past `u32::MAX`.
    #[must_use]
    pub fn next(self) -> Option<Self> {
        self.0.checked_add(1).map(Self)
    }

    /// The number.
    pub const fn get(self) -> u32 {
        self.0
    }

    /// The revision a [history cursor](crate::HistoryPosition) names.
    pub(crate) const fn from_cursor(n: u32) -> Self {
        Self(n)
    }
}

/// Every field of a [`Task`], for building one; [`Task::new`] checks the rules that
/// tie the claim epoch to the claims.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskParts {
    /// The pinned procedure run.
    pub procedure: Option<Box<crate::Run>>,
    /// The parent task and round served by this task.
    pub serves: Option<crate::Serves>,
    /// Questions and answers on this task.
    pub decisions: Vec<crate::Decision>,
    /// `uwb-17`.
    pub id: TaskId,
    /// The title.
    pub title: Title,
    /// The brief.
    pub body: String,
    /// What sort of work it is.
    pub kind: TaskKind,
    /// How urgent it is.
    pub priority: Priority,
    /// Its status and the data the status carries.
    pub state: TaskState,
    /// Free labels.
    pub labels: BTreeSet<String>,
    /// Acceptance criteria, each a line the worker must satisfy.
    pub acceptance: Vec<String>,
    /// Files the work is expected to touch, as hints.
    pub files: Vec<String>,
    /// The claim before the current one, or the last one if none is live.
    pub last_claim: Option<LastClaim>,
    /// How many times the task has been claimed.
    pub claim_epoch: ClaimEpoch,
    /// Hidden from `ready` until this time.
    pub defer_until: Option<Timestamp>,
    /// Its place among the tasks under the same epic, once somebody moved one there
    /// (docs/living-roadmap.md, "Order"). A task with one has a parent.
    pub rank: Option<Rank>,
    /// The record's revision.
    pub rev: Revision,
    /// The agent that created it, or whose report made a procedure step create it. None for a
    /// task created before Muster recorded it.
    pub created_by: Option<AgentId>,
    /// When it was created.
    pub created_at: Timestamp,
    /// When it last changed.
    pub updated_at: Timestamp,
}

/// A task as stored (docs/data-model.md). Its status, claim, blocked reason and
/// outcome are one [`TaskState`]; the claim epoch and last claim are private, so the
/// epoch rules hold for every `Task` that exists. The JSON is the flat record of
/// docs/data-model.md (`status`, `claim`, `blocked`, `outcome`, `report`), checked on
/// the way in ([`TaskRecord`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "TaskRecord", into = "TaskRecord")]
pub struct Task {
    /// The pinned procedure run.
    pub procedure: Option<Box<crate::Run>>,
    /// The parent task and round served by this task.
    pub serves: Option<crate::Serves>,
    /// Questions and answers on this task.
    pub decisions: Vec<crate::Decision>,
    /// `uwb-17`.
    pub id: TaskId,
    /// The title.
    pub title: Title,
    /// The brief.
    pub body: String,
    /// What sort of work it is.
    pub kind: TaskKind,
    /// How urgent it is.
    pub priority: Priority,
    /// Free labels.
    pub labels: BTreeSet<String>,
    /// Acceptance criteria, each a line the worker must satisfy.
    pub acceptance: Vec<String>,
    /// Files the work is expected to touch, as hints.
    pub files: Vec<String>,
    /// Hidden from `ready` until this time.
    pub defer_until: Option<Timestamp>,
    /// Its place among the tasks under the same epic, once somebody moved one there
    /// (docs/living-roadmap.md, "Order"). A task with one has a parent.
    pub rank: Option<Rank>,
    /// The record's revision.
    pub rev: Revision,
    /// The agent that created it, or whose report made a procedure step create it. None for a
    /// task created before Muster recorded it.
    pub created_by: Option<AgentId>,
    /// When it was created.
    pub created_at: Timestamp,
    /// When it last changed.
    pub updated_at: Timestamp,
    state: TaskState,
    last_claim: Option<LastClaim>,
    claim_epoch: ClaimEpoch,
}

/// Something Muster never does, found as it happens: a bug (exit 9). A task record whose
/// fields contradict each other, a project that stores a remote no `RepoRemote` parses, or a
/// query of the store's that would change the schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum InvariantViolation {
    /// In the JSON: `in_progress` without a claim, or a claim on any other status.
    #[error("status and claim disagree")]
    StatusAndClaim,
    /// In the JSON: `blocked` without a reason, or a reason on any other status.
    #[error("status and blocked reason disagree")]
    StatusAndBlocked,
    /// In the JSON: `closed` without an outcome, or an outcome or report on any other
    /// status.
    #[error("status and outcome disagree")]
    StatusAndOutcome,
    /// A project's stored repository mapping whose remote isn't a remote url, which
    /// [`crate::RepoRemote`] refuses on every write. The store logs the project and the text.
    #[error("a project stores a remote that isn't a remote url")]
    StoredRemote,
    /// A live claim whose epoch isn't the task's current epoch, or is zero.
    #[error("claim epoch differs from the task's epoch")]
    ClaimEpoch,
    /// A last claim from after the task's current epoch, or not before a live claim.
    #[error("last claim's epoch is later than the task's")]
    LastClaimEpoch,
    /// A query with a `DEFINE`, `ALTER` or `REMOVE` statement, which the store refuses
    /// before sending it: only migrations change the schema.
    #[error("a store query holds a schema statement")]
    SchemaStatement,
}

impl Task {
    /// Builds a task, checking the epoch rules: a live claim's epoch is the task's
    /// epoch (and not zero), and the last claim's epoch is before a live claim's, or
    /// at most the task's when none is live.
    ///
    /// # Errors
    /// The first rule the parts break.
    pub fn new(parts: TaskParts) -> Result<Self, InvariantViolation> {
        let epoch = parts.claim_epoch;
        if let Some(claim) = parts.state.claim()
            && (claim.epoch != epoch || claim.epoch == ClaimEpoch::NEVER)
        {
            return Err(InvariantViolation::ClaimEpoch);
        }
        if let Some(last) = &parts.last_claim {
            let ok = match parts.state.claim() {
                Some(_) => last.epoch < epoch,
                None => last.epoch <= epoch,
            };
            if !ok {
                return Err(InvariantViolation::LastClaimEpoch);
            }
        }
        Ok(Self {
            procedure: parts.procedure,
            serves: parts.serves,
            decisions: parts.decisions,
            id: parts.id,
            title: parts.title,
            body: parts.body,
            kind: parts.kind,
            priority: parts.priority,
            labels: parts.labels,
            acceptance: parts.acceptance,
            files: parts.files,
            defer_until: parts.defer_until,
            rank: parts.rank,
            rev: parts.rev,
            created_by: parts.created_by,
            created_at: parts.created_at,
            updated_at: parts.updated_at,
            state: parts.state,
            last_claim: parts.last_claim,
            claim_epoch: parts.claim_epoch,
        })
    }

    /// Every field, for changing the task and building it again with [`Task::new`].
    pub fn into_parts(self) -> TaskParts {
        TaskParts {
            procedure: self.procedure,
            serves: self.serves,
            decisions: self.decisions,
            id: self.id,
            title: self.title,
            body: self.body,
            kind: self.kind,
            priority: self.priority,
            state: self.state,
            labels: self.labels,
            acceptance: self.acceptance,
            files: self.files,
            last_claim: self.last_claim,
            claim_epoch: self.claim_epoch,
            defer_until: self.defer_until,
            rank: self.rank,
            rev: self.rev,
            created_by: self.created_by,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }

    /// Its status and the data the status carries.
    pub const fn state(&self) -> &TaskState {
        &self.state
    }

    /// Its status.
    pub const fn status(&self) -> Status {
        self.state.status()
    }

    /// The live claim, if it is in progress.
    pub const fn claim(&self) -> Option<&Claim> {
        self.state.claim()
    }

    /// The claim before the current one, or the last one if none is live.
    pub const fn last_claim(&self) -> Option<&LastClaim> {
        self.last_claim.as_ref()
    }

    /// How many times it has been claimed.
    pub const fn claim_epoch(&self) -> ClaimEpoch {
        self.claim_epoch
    }

    /// How much text it holds, in characters: its title, body, labels, acceptance criteria,
    /// file hints, blocked reason and closing report, its run's report and evidence, and its
    /// decisions: the fields a write can make as large as its request. A page of tasks is cut by the sum of these as well as by a count (GitHub
    /// #393). The store counts the same with SurrealQL's `string::len`, which counts
    /// characters too.
    pub fn text_len(&self) -> u64 {
        let chars = |s: &str| s.chars().count() as u64;
        let all = |v: &mut dyn Iterator<Item = &String>| v.map(|s| chars(s)).sum::<u64>();
        chars(self.title.as_str())
            + chars(&self.body)
            + all(&mut self.labels.iter())
            + all(&mut self.acceptance.iter())
            + all(&mut self.files.iter())
            + self.state.blocked().map_or(0, |b| chars(&b.reason))
            + self
                .state
                .closure()
                .and_then(|c| c.report.as_deref())
                .map_or(0, chars)
            + self.procedure.as_deref().map_or(0, crate::Run::text_len)
            + self
                .decisions
                .iter()
                .map(|d| {
                    chars(&d.question)
                        + all(&mut d.options.iter())
                        + d.answer.as_deref().map_or(0, chars)
                })
                .sum::<u64>()
    }
}

/// The flat record of docs/data-model.md, as stored and as JSON: a [`Task`] before its
/// fields are checked against each other. It is what a store decodes a stored row into, so
/// that a row that doesn't fit these types (a decode failure) and a row whose fields
/// disagree (an [`InvariantViolation`], from `Task::try_from`) are told apart.
///
/// Unknown keys are refused, so a field the schema has and this record lacks is a decode
/// failure, never dropped. The optional fields may be absent or `null`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskRecord {
    /// The pinned procedure run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub procedure: Option<Box<crate::Run>>,
    /// The parent task and round served by this task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serves: Option<crate::Serves>,
    /// Questions and answers on this task.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decisions: Vec<crate::Decision>,
    /// `uwb-17`.
    pub id: TaskId,
    /// The title.
    pub title: Title,
    /// The brief.
    #[serde(default)]
    pub body: String,
    /// What sort of work it is.
    #[serde(default)]
    pub kind: TaskKind,
    /// How urgent it is.
    #[serde(default)]
    pub priority: Priority,
    /// Its status, which [`TaskRecord::claim`], [`TaskRecord::blocked`],
    /// [`TaskRecord::outcome`] and [`TaskRecord::report`] must agree with.
    pub status: Status,
    /// Free labels.
    #[serde(default)]
    pub labels: BTreeSet<String>,
    /// Acceptance criteria.
    #[serde(default)]
    pub acceptance: Vec<String>,
    /// File hints.
    #[serde(default)]
    pub files: Vec<String>,
    /// The live claim: present exactly when the status is `in_progress`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<Claim>,
    /// The claim before the current one, or the last one if none is live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_claim: Option<LastClaim>,
    /// How many times the task has been claimed.
    pub claim_epoch: ClaimEpoch,
    /// Why it is blocked: present exactly when the status is `blocked`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<Blocked>,
    /// Hidden from `ready` until this time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defer_until: Option<Timestamp>,
    /// How it was closed: present exactly when the status is `closed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,
    /// The closing report: only on a `closed` task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
    /// Its place among the tasks under the same epic, once somebody moved one there
    /// (docs/living-roadmap.md, "Order"). A task with one has a parent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<Rank>,
    /// The record's revision.
    pub rev: Revision,
    /// The agent that created it, or whose report made a procedure step create it. None for a
    /// task created before Muster recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<AgentId>,
    /// When it was created.
    pub created_at: Timestamp,
    /// When it last changed.
    pub updated_at: Timestamp,
}

/// Checks the record: its status agrees with its claim, blocked reason, outcome and report,
/// then [`Task::new`]'s epoch rules.
impl TryFrom<TaskRecord> for Task {
    type Error = InvariantViolation;
    fn try_from(w: TaskRecord) -> Result<Self, InvariantViolation> {
        use InvariantViolation::{StatusAndBlocked, StatusAndClaim, StatusAndOutcome};
        let claimed = w.status.holds_claim();
        if claimed != w.claim.is_some() {
            return Err(StatusAndClaim);
        }
        if (w.status == Status::Blocked) != w.blocked.is_some() {
            return Err(StatusAndBlocked);
        }
        let closed = w.status == Status::Closed;
        if closed != w.outcome.is_some() || (!closed && w.report.is_some()) {
            return Err(StatusAndOutcome);
        }
        let state = match (w.status, w.claim, w.blocked, w.outcome) {
            (Status::InProgress, Some(claim), _, _) => TaskState::InProgress(claim),
            (Status::Blocked, _, Some(blocked), _) => TaskState::Blocked(blocked),
            (Status::Closed, _, _, Some(outcome)) => TaskState::Closed(Closure {
                outcome,
                report: w.report,
            }),
            (Status::Open, ..) => TaskState::Open,
            _ => return Err(StatusAndClaim),
        };
        Self::new(TaskParts {
            procedure: w.procedure,
            serves: w.serves,
            decisions: w.decisions,
            id: w.id,
            title: w.title,
            body: w.body,
            kind: w.kind,
            priority: w.priority,
            state,
            labels: w.labels,
            acceptance: w.acceptance,
            files: w.files,
            last_claim: w.last_claim,
            claim_epoch: w.claim_epoch,
            defer_until: w.defer_until,
            rank: w.rank,
            rev: w.rev,
            created_by: w.created_by,
            created_at: w.created_at,
            updated_at: w.updated_at,
        })
    }
}

impl From<Task> for TaskRecord {
    fn from(t: Task) -> Self {
        let status = t.state.status();
        let (claim, blocked, outcome, report) = match t.state {
            TaskState::Open => (None, None, None, None),
            TaskState::InProgress(c) => (Some(c), None, None, None),
            TaskState::Blocked(b) => (None, Some(b), None, None),
            TaskState::Closed(c) => (None, None, Some(c.outcome), c.report),
        };
        Self {
            procedure: t.procedure,
            serves: t.serves,
            decisions: t.decisions,
            id: t.id,
            title: t.title,
            body: t.body,
            kind: t.kind,
            priority: t.priority,
            status,
            labels: t.labels,
            acceptance: t.acceptance,
            files: t.files,
            claim,
            last_claim: t.last_claim,
            claim_epoch: t.claim_epoch,
            blocked,
            defer_until: t.defer_until,
            outcome,
            report,
            rank: t.rank,
            rev: t.rev,
            created_by: t.created_by,
            created_at: t.created_at,
            updated_at: t.updated_at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_len_counts_the_characters_of_every_text_field() {
        let t0: Timestamp = "2026-11-24T00:00:00Z".parse().unwrap();
        let parts = |state| TaskParts {
            procedure: None,
            serves: None,
            decisions: Vec::new(),
            id: "uwb-1".parse().unwrap(),
            title: Title::new("ñame").unwrap(),
            body: "✓ ok".to_owned(),
            kind: TaskKind::Task,
            priority: Priority::DEFAULT,
            state,
            labels: ["ab".to_owned()].into(),
            acceptance: vec!["c".to_owned(), "de".to_owned()],
            files: vec!["f".to_owned()],
            last_claim: None,
            claim_epoch: ClaimEpoch::NEVER,
            defer_until: None,
            rank: None,
            rev: Revision::FIRST,
            created_by: None,
            created_at: t0,
            updated_at: t0,
        };
        // 4 + 4 + 2 + 3 + 1: characters, so `ñ` and `✓` count one each.
        assert_eq!(Task::new(parts(TaskState::Open)).unwrap().text_len(), 14);
        let blocked = TaskState::Blocked(Blocked {
            reason: "why".to_owned(),
            on: BlockedOn::Person,
            since: t0,
        });
        assert_eq!(Task::new(parts(blocked)).unwrap().text_len(), 17);
        let closed = TaskState::Closed(Closure {
            outcome: Outcome::Done,
            report: Some("done".to_owned()),
        });
        assert_eq!(Task::new(parts(closed)).unwrap().text_len(), 18);
        // A run's report and evidence, as compact JSON: ["ñ ok",{"pr":5},[{"n":"ñ"}]].
        let mut following = parts(TaskState::Open);
        following.procedure = Some(Box::new(
            serde_json::from_value(serde_json::json!({
                "name": "pr", "version": 1, "step": "ci", "since": t0, "round": 1,
                "rounds": {"build": 1, "ci": 1}, "heads": [], "start": {"pr": 5},
                "evidence": {"build": {"fields": {"n": "ñ"}, "by": "mac:a", "at": t0, "round": 1}},
                "report": "ñ ok", "authors": ["mac:a"], "breaches": 0
            }))
            .unwrap(),
        ));
        assert_eq!(Task::new(following).unwrap().text_len(), 14 + 29);
        // A question (3), its options (2 + 1) and its answer (3).
        let mut asked = parts(TaskState::Open);
        asked.decisions = vec![
            serde_json::from_value(serde_json::json!({
                "n": 1, "question": "ñ?!", "options": ["ab", "✓"], "to": "person",
                "by": "mac:a", "at": t0, "answer": "yes"
            }))
            .unwrap(),
        ];
        assert_eq!(Task::new(asked).unwrap().text_len(), 14 + 3 + 3 + 3);
    }

    #[test]
    fn priority_accepts_0_to_4_only() {
        assert_eq!(Priority::try_from(4).map(Priority::get), Ok(4));
        assert_eq!(Priority::try_from(5), Err(PriorityOutOfRange(5)));
    }

    #[test]
    fn only_closed_clears_a_blocker_and_only_in_progress_holds_a_claim() {
        for s in [Status::Open, Status::InProgress, Status::Blocked] {
            assert!(s.is_blocking(), "{s:?}");
        }
        assert!(!Status::Closed.is_blocking());
        assert!(Status::InProgress.holds_claim());
        assert!(!Status::Blocked.holds_claim());
    }

    #[test]
    fn a_lease_ends_at_lease_until() {
        let t0: Timestamp = "2026-11-24T00:00:00Z".parse().unwrap();
        let claim = Claim {
            agent: "mac:w1".parse().unwrap(),
            token: ClaimToken::from_hex("0".repeat(64)).unwrap(),
            epoch: ClaimEpoch::NEVER.next().unwrap(),
            claimed_at: t0,
            lease_until: t0 + jiff::SignedDuration::from_mins(15),
            lease: None,
        };
        assert!(!claim.is_expired(t0 + jiff::SignedDuration::from_secs(899)));
        assert!(claim.is_expired(claim.lease_until));
    }

    #[test]
    fn titles_are_1_to_200_characters() {
        assert_eq!(Title::new("  "), Err(TitleError::Empty));
        assert!(Title::new("é".repeat(200)).is_ok());
        assert_eq!(Title::new("é".repeat(201)), Err(TitleError::TooLong));
    }

    fn epoch(n: u32) -> ClaimEpoch {
        (0..n).fold(ClaimEpoch::NEVER, |e, _| e.next().unwrap())
    }

    fn t0() -> Timestamp {
        "2026-11-24T00:00:00Z".parse().unwrap()
    }

    fn a_claim(e: u32) -> Claim {
        Claim {
            agent: "mac:w1".parse().unwrap(),
            token: ClaimToken::from_hex("ab".repeat(32)).unwrap(),
            epoch: epoch(e),
            claimed_at: t0(),
            lease_until: t0() + jiff::SignedDuration::from_mins(15),
            lease: None,
        }
    }

    fn last(e: u32, ended: ClaimEnd) -> LastClaim {
        LastClaim {
            agent: "mac:w0".parse().unwrap(),
            token: ClaimToken::from_hex("cd".repeat(32)).unwrap(),
            epoch: epoch(e),
            ended,
        }
    }

    fn parts(state: TaskState, claim_epoch: u32, last_claim: Option<LastClaim>) -> TaskParts {
        TaskParts {
            procedure: None,
            serves: None,
            decisions: Vec::new(),
            id: "uwb-17".parse().unwrap(),
            title: Title::new("Fix the parser").unwrap(),
            body: String::new(),
            kind: TaskKind::Task,
            priority: Priority::DEFAULT,
            state,
            labels: BTreeSet::new(),
            acceptance: Vec::new(),
            files: Vec::new(),
            last_claim,
            claim_epoch: epoch(claim_epoch),
            defer_until: None,
            rank: None,
            rev: Revision::FIRST,
            created_by: None,
            created_at: t0(),
            updated_at: t0(),
        }
    }

    #[test]
    fn every_state_round_trips_through_the_documented_flat_json() {
        let states = [
            (TaskState::Open, 0, None),
            (
                TaskState::InProgress(a_claim(2)),
                2,
                Some(last(1, ClaimEnd::Expired)),
            ),
            (
                TaskState::Blocked(Blocked {
                    reason: "needs a key".into(),
                    on: BlockedOn::Person,
                    since: t0(),
                }),
                1,
                Some(last(1, ClaimEnd::Released)),
            ),
            (
                TaskState::Closed(Closure {
                    outcome: Outcome::Done,
                    report: Some("done".into()),
                }),
                1,
                Some(last(1, ClaimEnd::Released)),
            ),
        ];
        for (state, e, last_claim) in states {
            let task = Task::new(parts(state, e, last_claim)).unwrap();
            let json = serde_json::to_value(&task).unwrap();
            assert_eq!(json["status"], serde_json::to_value(task.status()).unwrap());
            assert_eq!(json.get("claim").is_some(), task.claim().is_some());
            assert_eq!(
                json.get("blocked").is_some(),
                task.state().blocked().is_some()
            );
            assert_eq!(
                json.get("outcome").is_some(),
                task.state().closure().is_some()
            );
            let back: Task = serde_json::from_value(json).unwrap();
            assert_eq!(back, task);
        }
    }

    #[test]
    fn json_whose_status_and_data_disagree_is_refused() {
        let open =
            serde_json::to_value(Task::new(parts(TaskState::Open, 1, None)).unwrap()).unwrap();
        let cases = [
            (
                "status",
                serde_json::json!("in_progress"),
                "status and claim",
            ),
            (
                "claim",
                serde_json::to_value(a_claim(1)).unwrap(),
                "status and claim",
            ),
            ("status", serde_json::json!("blocked"), "status and blocked"),
            (
                "blocked",
                serde_json::json!({"reason": "r", "on": "person", "since": "2026-11-24T00:00:00Z"}),
                "status and blocked",
            ),
            ("outcome", serde_json::json!("done"), "status and outcome"),
            ("report", serde_json::json!("x"), "status and outcome"),
        ];
        for (field, value, want) in cases {
            let mut j = open.clone();
            j[field] = value;
            let err = serde_json::from_value::<Task>(j).unwrap_err().to_string();
            assert!(err.contains(want), "{field}: {err}");
        }
    }

    #[test]
    fn a_record_converts_to_its_task_or_names_the_rule_it_breaks() {
        let task = Task::new(parts(TaskState::InProgress(a_claim(2)), 2, None)).unwrap();
        let good = TaskRecord::from(task.clone());
        assert_eq!(Task::try_from(good.clone()), Ok(task));
        let mut no_claim = good.clone();
        no_claim.claim = None;
        let mut blocked = good.clone();
        blocked.status = Status::Blocked;
        blocked.claim = None;
        let mut reported = good.clone();
        reported.claim = None;
        reported.status = Status::Open;
        reported.report = Some("x".into());
        let mut stale = good;
        stale.claim_epoch = epoch(3);
        for (record, want) in [
            (no_claim, InvariantViolation::StatusAndClaim),
            (blocked, InvariantViolation::StatusAndBlocked),
            (reported, InvariantViolation::StatusAndOutcome),
            (stale, InvariantViolation::ClaimEpoch),
        ] {
            assert_eq!(Task::try_from(record), Err(want));
        }
    }

    #[test]
    fn a_record_with_a_field_it_lacks_doesnt_decode() {
        let mut json =
            serde_json::to_value(Task::new(parts(TaskState::Open, 0, None)).unwrap()).unwrap();
        assert!(serde_json::from_value::<TaskRecord>(json.clone()).is_ok());
        json["project"] = serde_json::json!("uwb");
        assert!(serde_json::from_value::<TaskRecord>(json).is_err());
    }

    #[test]
    fn the_epoch_rules_hold_for_every_task_that_exists() {
        use InvariantViolation::{ClaimEpoch as Epoch, LastClaimEpoch};
        let cases = [
            (parts(TaskState::InProgress(a_claim(1)), 2, None), Epoch),
            (parts(TaskState::InProgress(a_claim(0)), 0, None), Epoch),
            (
                parts(
                    TaskState::InProgress(a_claim(2)),
                    2,
                    Some(last(2, ClaimEnd::Expired)),
                ),
                LastClaimEpoch,
            ),
            (
                parts(TaskState::Open, 1, Some(last(2, ClaimEnd::Released))),
                LastClaimEpoch,
            ),
        ];
        for (p, want) in cases {
            assert_eq!(Task::new(p), Err(want));
        }
        assert!(Task::new(parts(TaskState::Open, 1, Some(last(1, ClaimEnd::Expired)))).is_ok());
    }

    #[test]
    fn json_that_breaks_the_epoch_rules_is_refused_on_the_way_in() {
        let held = serde_json::to_value(
            Task::new(parts(TaskState::InProgress(a_claim(2)), 2, None)).unwrap(),
        )
        .unwrap();
        let mut stale_claim = held.clone();
        stale_claim["claim_epoch"] = 3.into();
        let mut late_last = held;
        late_last["last_claim"] = serde_json::to_value(last(2, ClaimEnd::Expired)).unwrap();
        for (j, want) in [
            (stale_claim, "claim epoch differs"),
            (late_last, "last claim's epoch"),
        ] {
            let err = serde_json::from_value::<Task>(j).unwrap_err().to_string();
            assert!(err.contains(want), "{err}");
        }
    }
}
