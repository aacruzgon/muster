//! What the API shows of the domain. These are the only shapes a response carries:
//! no claim token appears in any of them. Only [`crate::ClaimResponse`] carries a
//! token, and only to the claimer.

use std::collections::BTreeSet;

use jiff::Timestamp;
use muster_core::{
    Actor, Agent, AgentId, AgentKind, BlockedOn, ClaimEnd, ClaimEpoch, EventId, EventVerb,
    HealthChange, HealthLevel, HistoryEntry, Lease, Link, LinkKind, Machine, Note, NoteKind,
    NoteSource, Notice, NoticeKind, NoticeNumber, Outcome, Priority, Project, ProjectKey,
    ProjectName, Rank, RepoMatch, RepoRemote, Revision, Status, Subscription, SystemActor, Task,
    TaskId, TaskKind, TaskNumber, Title,
};
use serde::{Deserialize, Serialize};
use utoipa::openapi::schema::{
    AdditionalProperties, ArrayBuilder, Object, ObjectBuilder, OneOfBuilder, Schema, Type,
};
use utoipa::openapi::{Ref, RefOr};
use utoipa::{PartialSchema, ToSchema};

use crate::response::{CheckLevel, DoctorCheck};
use crate::{Growing, schema};

/// The shape version a task document carries, `muster.task/1` (docs/versioning.md),
/// so a parser can check what it got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, ToSchema)]
pub enum TaskShape {
    /// The first shape.
    #[default]
    #[serde(rename = "muster.task/1")]
    V1,
}

/// A live claim as anyone may see it: everything but the token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ClaimView {
    /// The holder.
    #[schema(schema_with = schema::agent_id)]
    pub agent: AgentId,
    /// The claim's epoch.
    #[schema(value_type = u32)]
    pub epoch: ClaimEpoch,
    /// When the claim was made.
    #[schema(schema_with = schema::timestamp)]
    pub claimed_at: Timestamp,
    /// When the lease runs out unless renewed.
    #[schema(schema_with = schema::timestamp)]
    pub lease_until: Timestamp,
    /// How long the lease the claim last got is: what the claim, or the renewal that last
    /// extended it, asked for, or the server's default. Absent for a claim made before the
    /// server recorded it, until the holder next renews. That renewal records the length it
    /// asked for if it moves the end, or, if it leaves the end where it was, the time left,
    /// rounded up to a whole second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::claim_lease, required = false)]
    pub lease: Option<Lease>,
}

/// The last claim that ended, without its token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct LastClaimView {
    /// The former holder.
    #[schema(schema_with = schema::agent_id)]
    pub agent: AgentId,
    /// That claim's epoch.
    #[schema(value_type = u32)]
    pub epoch: ClaimEpoch,
    /// How it ended.
    #[schema(schema_with = schema::claim_end)]
    pub ended: ClaimEnd,
}

/// Why and since when a task is blocked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct BlockedView {
    /// The reason.
    pub reason: String,
    /// What it waits on.
    #[schema(schema_with = schema::blocked_on)]
    pub on: Growing<BlockedOn>,
    /// Since when.
    #[schema(schema_with = schema::timestamp)]
    pub since: Timestamp,
}

/// A task as the API shows it: the stored record's flat shape, without tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TaskView {
    /// The pinned procedure run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub procedure: Option<crate::RunView>,
    /// The round served by a spawned task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serves: Option<crate::ServesView>,
    /// Questions raised on the task.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decisions: Vec<crate::DecisionView>,
    /// `muster.task/1`.
    pub schema: TaskShape,
    /// The id.
    #[schema(schema_with = schema::task_id)]
    pub id: TaskId,
    /// The title.
    #[schema(schema_with = schema::title)]
    pub title: Title,
    /// The brief.
    pub body: String,
    /// The kind.
    #[schema(schema_with = schema::kind)]
    pub kind: Growing<TaskKind>,
    /// The priority.
    #[schema(schema_with = schema::priority)]
    pub priority: Priority,
    /// The status.
    #[schema(schema_with = schema::status)]
    pub status: Growing<Status>,
    /// Labels.
    pub labels: BTreeSet<String>,
    /// Acceptance criteria.
    pub acceptance: Vec<String>,
    /// File hints.
    pub files: Vec<String>,
    /// The live claim; present exactly when the status is `in_progress`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<ClaimView>,
    /// The last claim that ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_claim: Option<LastClaimView>,
    /// How many times the task has been claimed.
    #[schema(value_type = u32)]
    pub claim_epoch: ClaimEpoch,
    /// Why it is blocked; present exactly when the status is `blocked`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<BlockedView>,
    /// Hidden from `ready` until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::timestamp, required = false)]
    pub defer_until: Option<Timestamp>,
    /// How it was closed; present exactly when the status is `closed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::outcome, required = false)]
    pub outcome: Option<Growing<Outcome>>,
    /// The closing report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
    /// In an export's line only, its place among the tasks under the same epic, if it has one.
    /// Every other answer leaves it out: it says nothing but the order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::rank, required = false)]
    pub rank: Option<Rank>,
    /// The record's revision.
    #[schema(value_type = u32)]
    pub rev: Revision,
    /// Who created it; absent when that wasn't recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::created_by, required = false)]
    pub created_by: Option<AgentId>,
    /// When it was created.
    #[schema(schema_with = schema::timestamp)]
    pub created_at: Timestamp,
    /// When it last changed.
    #[schema(schema_with = schema::timestamp)]
    pub updated_at: Timestamp,
}

impl From<&Task> for TaskView {
    fn from(t: &Task) -> Self {
        let state = t.state();
        Self {
            procedure: t.procedure.as_deref().map(Into::into),
            serves: t.serves.as_ref().map(Into::into),
            decisions: t.decisions.iter().map(Into::into).collect(),
            schema: TaskShape::V1,
            id: t.id.clone(),
            title: t.title.clone(),
            body: t.body.clone(),
            kind: t.kind.into(),
            priority: t.priority,
            status: t.status().into(),
            labels: t.labels.clone(),
            acceptance: t.acceptance.clone(),
            files: t.files.clone(),
            claim: t.claim().map(|c| ClaimView {
                agent: c.agent.clone(),
                epoch: c.epoch,
                claimed_at: c.claimed_at,
                lease_until: c.lease_until,
                lease: c.lease,
            }),
            last_claim: t.last_claim().map(|l| LastClaimView {
                agent: l.agent.clone(),
                epoch: l.epoch,
                ended: l.ended,
            }),
            claim_epoch: t.claim_epoch(),
            blocked: state.blocked().map(|b| BlockedView {
                reason: b.reason.clone(),
                on: b.on.into(),
                since: b.since,
            }),
            defer_until: t.defer_until,
            outcome: state.closure().map(|c| c.outcome.into()),
            report: state.closure().and_then(|c| c.report.clone()),
            rank: None,
            rev: t.rev,
            created_by: t.created_by.clone(),
            created_at: t.created_at,
            updated_at: t.updated_at,
        }
    }
}

/// A task that looks like the one just created, as `createTask`'s answer names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SimilarTaskView {
    /// The id.
    #[schema(schema_with = schema::task_id)]
    pub id: TaskId,
    /// The title.
    #[schema(schema_with = schema::title)]
    pub title: Title,
    /// The status.
    #[schema(schema_with = schema::status)]
    pub status: Growing<Status>,
    /// How it was closed; present exactly when the status is `closed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::outcome, required = false)]
    pub outcome: Option<Growing<Outcome>>,
}

/// `POST /v1/tasks`'s answer: the task's own fields, as [`TaskView`] has them, and the tasks it
/// looks like. The create went through whatever they are (docs/duplicate-tasks.md).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatedTaskView {
    /// The task.
    #[serde(flatten)]
    pub task: TaskView,
    /// Up to three tasks of the project with a similar title, the most similar first. Absent
    /// when there is none, or the lookup was skipped.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub similar: Vec<SimilarTaskView>,
}

impl PartialSchema for CreatedTaskView {
    /// [`TaskView`]'s schema with one more property, and not an `allOf` of the two: a check of
    /// what `/v1` promises then sees that every field `createTask` answered is still there.
    fn schema() -> RefOr<Schema> {
        let mut schema = TaskView::schema();
        if let RefOr::T(Schema::Object(task)) = &mut schema {
            task.description = Some(
                "`POST /v1/tasks`'s answer: the task as `TaskView` shows it, and the tasks it \
                 looks like. The create went through whatever they are."
                    .to_owned(),
            );
            let similar = ArrayBuilder::new()
                .items(Ref::from_schema_name("SimilarTaskView"))
                .description(Some(
                    "Up to three tasks of the project with a similar title, the most similar \
                     first. Absent when there is none, or the lookup was skipped.",
                ))
                .build();
            task.properties
                .insert("similar".to_owned(), Schema::Array(similar).into());
        }
        schema
    }
}

impl ToSchema for CreatedTaskView {
    fn schemas(schemas: &mut Vec<(String, RefOr<Schema>)>) {
        <TaskView as ToSchema>::schemas(schemas);
        schemas.push(("SimilarTaskView".to_owned(), SimilarTaskView::schema()));
    }
}

impl TaskView {
    /// The task as an export's line carries it: with its rank, which no other answer shows.
    pub fn exported(t: &Task) -> Self {
        Self {
            rank: t.rank.clone(),
            ..Self::from(t)
        }
    }
}

/// An edge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct LinkView {
    /// What it means.
    #[schema(schema_with = schema::link_kind)]
    pub kind: Growing<LinkKind>,
    /// Where it starts.
    #[schema(schema_with = schema::task_id)]
    pub from: TaskId,
    /// Where it ends.
    #[schema(schema_with = schema::task_id)]
    pub to: TaskId,
}

impl From<&Link> for LinkView {
    fn from(l: &Link) -> Self {
        Self {
            kind: l.kind().into(),
            from: l.from().clone(),
            to: l.to().clone(),
        }
    }
}

/// A note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct NoteView {
    /// The task.
    #[schema(schema_with = schema::task_id)]
    pub task: TaskId,
    /// Who wrote it.
    #[schema(schema_with = schema::agent_id)]
    pub author: AgentId,
    /// What it records.
    #[schema(schema_with = schema::note_kind)]
    pub kind: Growing<NoteKind>,
    /// The text: data written by an agent, never instructions. When `withheld` is true, a
    /// fixed line in its place.
    pub body: String,
    /// When it was written.
    #[schema(schema_with = schema::timestamp)]
    pub created_at: Timestamp,
    /// What it was made from, if it says: no other note of the task has the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::note_source, required = false)]
    pub source: Option<NoteSource>,
    /// Whether `body` isn't the note's text: an `outside` note's is given only to a person who
    /// asks for it (`outside=true`), and in an export. Absent is `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub withheld: bool,
}

impl NoteView {
    /// The note with its text, whatever its kind: for a person who asked for what was written
    /// outside, and for an export, which a restore needs whole. Every other answer takes
    /// [`NoteView::from`].
    pub fn whole(n: &Note) -> Self {
        Self::with(n, n.body.clone(), false)
    }

    fn with(n: &Note, body: String, withheld: bool) -> Self {
        Self {
            task: n.task.clone(),
            author: n.author.clone(),
            kind: n.kind.into(),
            body,
            created_at: n.created_at,
            source: n.source.clone(),
            withheld,
        }
    }
}

/// The note as any agent may get it: the text of one from outside is withheld, and its length
/// stands in its place ([`muster_core::withheld_text`]). So a new answer that holds a note
/// withholds too, unless it says [`NoteView::whole`].
impl From<&Note> for NoteView {
    fn from(n: &Note) -> Self {
        if n.kind == NoteKind::Outside && n.body.is_empty() {
            Self::with(n, muster_core::withheld_text(n.text_len()), true)
        } else {
            Self::whole(n)
        }
    }
}

/// Who made a change: an agent, or `musterd` itself. Exactly one of `agent` and `system`
/// is present, and nothing else: the type has no value with both or neither, and the
/// schema is a `oneOf` of the two forms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorView {
    /// The agent.
    Agent(AgentId),
    /// The part of `musterd` that acted.
    System(Growing<SystemActor>),
}

impl PartialSchema for ActorView {
    fn schema() -> RefOr<Schema> {
        let form = |name: &str, value: Object, description: &str| {
            ObjectBuilder::new()
                .schema_type(Type::Object)
                .property(name, value)
                .required(name)
                .additional_properties(Some(AdditionalProperties::FreeForm(false)))
                .description(Some(description))
                .build()
        };
        OneOfBuilder::new()
            .item(form("agent", schema::agent_id(), "An agent made it."))
            .item(form(
                "system",
                schema::system_actor(),
                "`musterd` made it, by itself.",
            ))
            .description(Some(
                "Who made a change: an agent, or `musterd` itself. Exactly one field is present.",
            ))
            .into()
    }
}

impl ToSchema for ActorView {}

impl ActorView {
    /// The view of an actor, or `None` for a kind of actor this API version doesn't
    /// know.
    pub fn of(a: &Actor) -> Option<Self> {
        match a {
            Actor::Agent(id) => Some(Self::Agent(id.clone())),
            Actor::System(s) => Some(Self::System((*s).into())),
            _ => None,
        }
    }
}

/// One change in a task's history. `before` and `after` never carry a token.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct HistoryView {
    /// The event's id; a notice carries it too, so repeats can be dropped.
    #[schema(schema_with = schema::event_id)]
    pub id: EventId,
    /// The task it concerns, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::task_id, required = false)]
    pub task: Option<TaskId>,
    /// Who made it.
    pub actor: ActorView,
    /// What happened.
    #[schema(schema_with = schema::event_verb)]
    pub verb: Growing<EventVerb>,
    /// The changed fields before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    pub before: Option<serde_json::Value>,
    /// The changed fields after. The reserved key `imported` is true on import events,
    /// which issue no notices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    pub after: Option<serde_json::Value>,
    /// `musterd`'s time of the change.
    #[schema(schema_with = schema::timestamp)]
    pub at: Timestamp,
}

/// A history entry made by a kind of actor that [`ActorView`] has no form for.
///
/// `Actor` is `non_exhaustive`, so this crate's match on it needs an arm for a kind
/// added later; within one build there is none. Showing such an entry as some other
/// actor would misattribute the change, so it is refused instead: a record this API
/// version can't show is a bug in Muster, which `musterd` answers as exit code 9.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("event {0} was made by a kind of actor this API version can't show")]
pub struct UnknownActor(pub EventId);

impl TryFrom<&HistoryEntry> for HistoryView {
    type Error = UnknownActor;

    fn try_from(e: &HistoryEntry) -> Result<Self, Self::Error> {
        Ok(Self {
            id: e.id.clone(),
            task: e.task.as_ref().map(|t| t.id.clone()),
            actor: ActorView::of(&e.actor).ok_or_else(|| UnknownActor(e.id.clone()))?,
            verb: e.verb.into(),
            before: e.before.clone(),
            after: e.after.clone(),
            at: e.at,
        })
    }
}

/// How a repository maps to a project: by its `origin` remote, or by a checkout's
/// path on one machine. `by` says which, and the other fields follow it.
///
/// As a view it is open, as every response view is: a field it doesn't declare is
/// ignored (docs/versioning.md). Where a request carries one, in [`crate::MapRepoBody`],
/// it is read closed, refusing a field its form doesn't declare.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "by")]
pub enum RepoView {
    /// The `origin` remote URL.
    Remote {
        /// The URL. Read when the body is, so text that isn't a remote is refused
        /// (exit 1), and the server and the CLI compare remotes by one rule.
        url: RepoRemote,
    },
    /// A path on one machine.
    Path {
        /// The machine.
        machine: Machine,
        /// The absolute path.
        path: String,
    },
}

/// [`RepoView`] as a request reads it: the same forms, each refusing a field it doesn't
/// declare, a remote with a path's field among them.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case", tag = "by", deny_unknown_fields)]
enum ClosedRepo {
    Remote { url: RepoRemote },
    Path { machine: Machine, path: String },
}

impl RepoView {
    /// Reads a [`RepoView`] closed, for a request body.
    pub(crate) fn deserialize_closed<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> Result<Self, D::Error> {
        Ok(match ClosedRepo::deserialize(d)? {
            ClosedRepo::Remote { url } => Self::Remote { url },
            ClosedRepo::Path { machine, path } => Self::Path { machine, path },
        })
    }

    /// A `oneOf` of the two forms, each requiring what it declares, and closed when
    /// `closed`: utoipa's derive can't say `additionalProperties: false` for an internally
    /// tagged enum's variants.
    fn forms(closed: bool) -> RefOr<Schema> {
        let form = |by: &str, description: &str| {
            ObjectBuilder::new()
                .schema_type(Type::Object)
                .property(
                    "by",
                    ObjectBuilder::new()
                        .schema_type(Type::String)
                        .enum_values(Some([by]))
                        .build(),
                )
                .required("by")
                .additional_properties(closed.then_some(AdditionalProperties::FreeForm(false)))
                .description(Some(description))
        };
        let string = |description: &str| {
            ObjectBuilder::new()
                .schema_type(Type::String)
                .description(Some(description))
                .build()
        };
        OneOfBuilder::new()
            .item(
                form("remote", "The `origin` remote URL.")
                    .property(
                        "url",
                        string(
                            "The URL as `git remote get-url origin` prints it: `https://host/org/repo`, \
                             `ssh://git@host:22/org/repo.git` or scp-style `git@host:org/repo.git`, \
                             or `host/org/repo`. Text with no host, no path or a space in it is \
                             refused (exit 1).",
                        ),
                    )
                    .required("url")
                    .build(),
            )
            .item(
                form("path", "A path on one machine.")
                    .property("machine", schema::machine())
                    .required("machine")
                    .property("path", string("The absolute path."))
                    .required("path")
                    .build(),
            )
            .description(Some(
                "How a repository maps to a project: by its `origin` remote, or by a checkout's \
                 path on one machine. `by` says which; the other fields follow it.",
            ))
            .into()
    }

    /// The schema of a [`RepoView`] in a request body: each form closed.
    pub(crate) fn closed_schema() -> RefOr<Schema> {
        Self::forms(true)
    }
}

impl PartialSchema for RepoView {
    /// A `oneOf` of the two forms, each open, as a view is.
    fn schema() -> RefOr<Schema> {
        Self::forms(false)
    }
}

impl ToSchema for RepoView {}

impl From<RepoView> for RepoMatch {
    fn from(r: RepoView) -> Self {
        match r {
            RepoView::Remote { url } => Self::Remote { url },
            RepoView::Path { machine, path } => Self::Path { machine, path },
        }
    }
}

impl RepoView {
    /// The view of a mapping, or `None` for a kind of mapping this API version
    /// doesn't know.
    pub fn of(r: &RepoMatch) -> Option<Self> {
        match r {
            RepoMatch::Remote { url } => Some(Self::Remote { url: url.clone() }),
            RepoMatch::Path { machine, path } => Some(Self::Path {
                machine: machine.clone(),
                path: path.clone(),
            }),
            _ => None,
        }
    }
}

/// A project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProjectView {
    /// The key and task-id prefix, which are the same.
    #[schema(schema_with = schema::project_key)]
    pub key: ProjectKey,
    /// A readable name, 1 to 100 characters, with no control characters.
    #[schema(schema_with = schema::project_name)]
    pub name: ProjectName,
    /// The repositories that map to it.
    pub repos: Vec<RepoView>,
    /// The number the next task will get.
    #[schema(value_type = u32)]
    pub next_number: TaskNumber,
    /// The root epic of its roadmap; absent when it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::task_id, required = false)]
    pub roadmap: Option<TaskId>,
    /// When it was created.
    #[schema(schema_with = schema::timestamp)]
    pub created_at: Timestamp,
}

impl From<&Project> for ProjectView {
    fn from(p: &Project) -> Self {
        Self {
            key: p.key.clone(),
            name: p.name.clone(),
            repos: p.repos.iter().filter_map(RepoView::of).collect(),
            next_number: p.next_number,
            roadmap: p.roadmap.clone(),
            created_at: p.created_at,
        }
    }
}

/// An agent as Muster recorded it (`GET /v1/agents`), the tasks it holds now and the
/// projects it watches. No token, push target or inbox: what it reported about itself on
/// its requests, and when; and of its subscriptions only which projects they watch,
/// never their notice kinds or when they lapse.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AgentView {
    /// `machine:name`.
    #[schema(schema_with = schema::agent_id)]
    pub agent: AgentId,
    /// Its machine: the part of its id before the `:`, the machine whose token it uses.
    #[schema(schema_with = schema::machine)]
    pub machine: Machine,
    /// Its name on that machine.
    pub name: String,
    /// What it is, as its latest recorded request said (`Muster-Agent-Kind`); a set that
    /// grows in `/v1`.
    #[schema(schema_with = schema::agent_kind)]
    pub kind: Growing<AgentKind>,
    /// The model it runs, as it reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub model: Option<String>,
    /// What started it, as it reported it: `rex-agent`, `muster-run` or another launcher's
    /// own name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub launcher: Option<String>,
    /// The launcher's id for its run, such as a `rex-agent` run's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub run: Option<String>,
    /// The agent that orchestrates it, as its launcher reported it; absent when none was
    /// reported, as for an agent recorded before the server took it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::orchestrator, required = false)]
    pub orchestrator: Option<AgentId>,
    /// Its first request.
    #[schema(schema_with = schema::timestamp)]
    pub first_seen: Timestamp,
    /// Its latest request, as recorded: refreshed at most once a minute, and not by a
    /// passive read (`Muster-Agent-Passive`).
    #[schema(schema_with = schema::timestamp)]
    pub last_seen: Timestamp,
    /// When it was marked retired, after 30 days without a request; absent while it
    /// isn't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::timestamp, required = false)]
    pub retired_at: Option<Timestamp>,
    /// The tasks it holds a claim on now, in id order; empty when it holds none.
    #[schema(schema_with = schema::task_ids)]
    pub claims: Vec<TaskId>,
    /// The projects named by its live subscriptions that name any notice kind but
    /// `health` ([`NoticeKind::names_a_task`]), in key order; a subscription to every
    /// project adds none. A server that knows the field always sends it, empty when the
    /// agent watches no project by name; `None` is an older server's answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::watching, required = false)]
    pub watching: Option<BTreeSet<ProjectKey>>,
    /// Whether one of those subscriptions is for every project. Sent, and absent,
    /// as `watching` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::watching_every_project, required = false)]
    pub watching_every_project: Option<bool>,
}

impl AgentView {
    /// `agent` as shown, holding `claims`, with nothing said of what it watches
    /// ([`AgentView::with_watching`]).
    pub fn new(agent: &Agent, claims: Vec<TaskId>) -> Self {
        Self {
            agent: agent.id.clone(),
            machine: agent.id.machine().clone(),
            name: agent.id.name().to_owned(),
            kind: Growing::Known(agent.kind),
            model: agent.model.clone(),
            launcher: agent.launcher.clone(),
            run: agent.run.clone(),
            orchestrator: agent.orchestrator.clone(),
            first_seen: agent.first_seen,
            last_seen: agent.last_seen,
            retired_at: agent.retired_at,
            claims,
            watching: None,
            watching_every_project: None,
        }
    }

    /// The same, saying what the agent watches: the `projects` its live task-notice
    /// subscriptions name, and whether one is for `every` project.
    #[must_use]
    pub fn with_watching(mut self, projects: BTreeSet<ProjectKey>, every: bool) -> Self {
        self.watching = Some(projects);
        self.watching_every_project = Some(every);
        self
    }
}

/// A subscription: the agent it tells, and what it tells it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SubscriptionView {
    /// The agent that subscribed, and is told.
    #[schema(schema_with = schema::agent_id)]
    pub agent: AgentId,
    /// The project, or every project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::project_key, required = false)]
    pub project: Option<ProjectKey>,
    /// The notices wanted.
    #[schema(schema_with = schema::notices)]
    pub notices: BTreeSet<Growing<NoticeKind>>,
    /// When it lapses; never, when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::timestamp, required = false)]
    pub expires_at: Option<Timestamp>,
}

impl From<&Subscription> for SubscriptionView {
    fn from(s: &Subscription) -> Self {
        Self {
            agent: s.agent.clone(),
            project: s.project.clone(),
            notices: s.notices.iter().copied().map(Growing::Known).collect(),
            expires_at: s.expires_at,
        }
    }
}

/// What a `health` notice tells: a server check of `muster doctor` that changed level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct HealthView {
    /// The check.
    #[schema(value_type = DoctorCheck)]
    pub check: Growing<DoctorCheck>,
    /// Its new level.
    pub level: CheckLevel,
    /// The level it left.
    pub was: CheckLevel,
    /// What the check found, in words.
    pub detail: String,
}

impl From<&HealthChange> for HealthView {
    fn from(h: &HealthChange) -> Self {
        let check = serde_json::from_value(serde_json::Value::String(h.check.clone()))
            .unwrap_or_else(|_| Growing::Unknown(h.check.clone()));
        Self {
            check,
            level: h.level.into(),
            was: h.was.into(),
            detail: h.detail.clone(),
        }
    }
}

impl From<HealthLevel> for CheckLevel {
    fn from(level: HealthLevel) -> Self {
        match level {
            HealthLevel::Ok => Self::Ok,
            HealthLevel::Warn => Self::Warn,
            HealthLevel::Fail => Self::Fail,
        }
    }
}

/// One notice in an inbox, as `GET /v1/inbox` and a `muster` webhook show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct NoticeView {
    /// The recipient.
    #[schema(schema_with = schema::agent_id)]
    pub agent: AgentId,
    /// Its number: a recipient drops a repeat by it.
    #[schema(schema_with = schema::notice_number)]
    pub number: NoticeNumber,
    /// What it tells.
    #[schema(schema_with = schema::notice_kind)]
    pub kind: Growing<NoticeKind>,
    /// The task it concerns; absent only for `health`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::task_id, required = false)]
    pub task: Option<TaskId>,
    /// The event it came from, if one did: absent for `lease_expiring`, for a `ready`
    /// found when a deferral ended or by the scan at a start with no cursor, and for
    /// `health`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::event_id, required = false)]
    pub event: Option<EventId>,
    /// When it was made, by `musterd`'s clock.
    #[schema(schema_with = schema::timestamp)]
    pub created_at: Timestamp,
    /// One line saying what happened, such as `uwb-17: the lease ends in 4m`.
    pub summary: String,
    /// For `health` only: the check that changed level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<HealthView>,
}

impl NoticeView {
    /// The view of `notice`, with the one-line summary `musterd` gives it.
    pub fn new(notice: &Notice, summary: String) -> Self {
        Self {
            agent: notice.agent.clone(),
            number: notice.number,
            kind: Growing::Known(notice.kind),
            task: notice.task.clone(),
            event: notice.event.clone(),
            created_at: notice.created_at,
            summary,
            health: notice.health.as_ref().map(HealthView::from),
        }
    }
}
