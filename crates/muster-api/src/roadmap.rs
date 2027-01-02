//! A project's roadmap on the wire (docs/living-roadmap.md, "Contract and schema").

use core::num::TryFromIntError;

use jiff::Timestamp;
use muster_core::{
    Adopt, AgentId, BlockedOn, Destination, DisplayStatus, Drift, DriftKind, NamedTask, Neighbour,
    Outcome, PhaseState, Place, Placed, PlanChange, PlanChangeKind, PlanReason, Position, Progress,
    ProjectKey, Roadmap, RoadmapChange, RoadmapDecision, RoadmapNode, RoadmapRequest, RootEpic,
    Status, TaskId, TaskKind, Title,
};
use serde::{Deserialize, Serialize};
use utoipa::openapi::RefOr;
use utoipa::openapi::schema::{
    AdditionalProperties, ArrayBuilder, Object, ObjectBuilder, OneOfBuilder, Schema, Type,
};
use utoipa::{IntoParams, PartialSchema, ToSchema};

use crate::{ActorView, Growing, LinkView, schema};

/// `GET /v1/projects/{key}/roadmap`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct RoadmapParams {
    /// Only this phase, epic or task, with what is under it; the whole plan when absent.
    #[param(value_type = Option<schema::TaskIdParam>, inline)]
    pub under: Option<TaskId>,
    /// Include the closed tasks. Closed phases are there without it.
    #[serde(default)]
    pub closed: bool,
    /// The plan as it was then, worked out from each task's events since. Refused (exit 1) for a
    /// time still to come, before the project was created or imported, or more than 365 days ago,
    /// since events are kept no longer; and with `since` or `summary`.
    #[param(value_type = Option<schema::TimestampParam>, inline)]
    pub at: Option<Timestamp>,
    /// The plan as it is, with what has changed since then (`changes`) and how many tasks each
    /// epic has gained (`added`). Refused as `at` is.
    #[param(value_type = Option<schema::TimestampParam>, inline)]
    pub since: Option<Timestamp>,
    /// Everything but `nodes`, `unplaced` and `drift`: an entry in a list of roadmaps. Refused
    /// with `under`, `closed`, `at` or `since` (exit 1).
    #[serde(default)]
    pub summary: bool,
}

/// The order in which ready tasks are listed or picked, other than priority, then age.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PickOrder {
    /// The project's plan: its roadmap's order.
    Roadmap,
}

/// `POST /v1/projects/{key}/roadmap`: every change in one transaction, or none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RoadmapBody {
    /// Why, in the event of each task that moves: 1 to 1000 characters, not only whitespace.
    #[schema(schema_with = schema::plan_reason)]
    pub reason: PlanReason,
    /// Answer what would change, and write nothing.
    #[serde(default)]
    pub dry_run: bool,
    /// The changes, 1 to 100, in order: each sees the plan as those before it leave it.
    #[schema(min_items = 1, max_items = 100)]
    pub changes: Vec<RoadmapChangeBody>,
}

/// One change to a plan; `change` says which, and a field its form doesn't declare is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "change", deny_unknown_fields)]
pub enum RoadmapChangeBody {
    /// Names the project's root, at most once in a request.
    Root {
        /// Create an epic with this title as the root. One of `title` and `epic`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<Title>,
        /// Name this one, which the project has and which is under nothing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        epic: Option<TaskId>,
        /// The epics to put under it as phases, in this order.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        adopt: Vec<TaskId>,
        /// Adopt every epic of the project that is under nothing, instead of naming them.
        #[serde(default, skip_serializing_if = "core::ops::Not::not")]
        adopt_all: bool,
    },
    /// Moves a task, with one of `under`, `before`, `after` and `"out": true`.
    Place {
        /// The task.
        task: TaskId,
        /// To the end of this epic.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        under: Option<TaskId>,
        /// Just before this task, under what that is under.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<TaskId>,
        /// Just after this task.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<TaskId>,
        /// Out of the epic it is under.
        #[serde(default, skip_serializing_if = "core::ops::Not::not")]
        out: bool,
    },
    /// Puts tasks that exist in place of others.
    Replace {
        /// The tasks to close as `superseded`.
        old: Vec<TaskId>,
        /// The tasks that take their place and their `blocks` links.
        with: Vec<TaskId>,
    },
}

/// A change whose fields don't go together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RoadmapBodyError {
    /// A `root` with both a title and an epic, or neither.
    #[error("a root has either the title of a new epic or the id of an epic")]
    Root,
    /// A `root` that names epics to adopt and asks for all of them.
    #[error("a root names the epics it adopts or adopts all, not both")]
    Adopt,
    /// A `place` with no destination, or more than one.
    #[error("a place has one of under, before, after or out")]
    Destination,
}

impl TryFrom<RoadmapChangeBody> for RoadmapChange {
    type Error = RoadmapBodyError;

    fn try_from(body: RoadmapChangeBody) -> Result<Self, RoadmapBodyError> {
        Ok(match body {
            RoadmapChangeBody::Root {
                title,
                epic,
                adopt,
                adopt_all,
            } => Self::Root {
                epic: match (title, epic) {
                    (Some(title), None) => RootEpic::New(title),
                    (None, Some(epic)) => RootEpic::Existing(epic),
                    _ => return Err(RoadmapBodyError::Root),
                },
                adopt: match (adopt_all, adopt.is_empty()) {
                    (true, true) => Adopt::All,
                    (true, false) => return Err(RoadmapBodyError::Adopt),
                    (false, _) => Adopt::These(adopt),
                },
            },
            RoadmapChangeBody::Place {
                task,
                under,
                before,
                after,
                out,
            } => {
                let mut to = [
                    under.map(Destination::Under),
                    before.map(Destination::Before),
                    after.map(Destination::After),
                    out.then_some(Destination::Out),
                ]
                .into_iter()
                .flatten();
                match (to.next(), to.next()) {
                    (Some(to), None) => Self::Place { task, to },
                    _ => return Err(RoadmapBodyError::Destination),
                }
            }
            RoadmapChangeBody::Replace { old, with } => Self::Replace { old, with },
        })
    }
}

impl TryFrom<RoadmapBody> for RoadmapRequest {
    type Error = RoadmapBodyError;

    fn try_from(body: RoadmapBody) -> Result<Self, RoadmapBodyError> {
        let changes = body.changes.into_iter().map(TryInto::try_into);
        Ok(Self {
            reason: body.reason,
            changes: changes.collect::<Result<_, _>>()?,
        })
    }
}

impl PartialSchema for RoadmapChangeBody {
    /// A `oneOf` of the three forms, each closed: utoipa's derive can't say
    /// `additionalProperties: false` for an internally tagged enum's variants.
    fn schema() -> RefOr<Schema> {
        let form = |change: &str, description: &str| {
            let tag = ObjectBuilder::new()
                .schema_type(Type::String)
                .enum_values(Some([change]));
            ObjectBuilder::new()
                .schema_type(Type::Object)
                .property("change", tag)
                .required("change")
                .additional_properties(Some(AdditionalProperties::FreeForm(false)))
                .description(Some(description))
        };
        let told = |object: Object, description: &str| {
            ObjectBuilder::from(object)
                .description(Some(description))
                .build()
        };
        let id = |description: &str| told(schema::task_id(), description);
        let maybe = |description: &str| schema::or_null(id(description));
        let ids = |least: usize, description: &str| {
            ArrayBuilder::new()
                .items(schema::task_id())
                .min_items((least > 0).then_some(least))
                .unique_items(true)
                .description(Some(description))
        };
        let flag = |description: &str| {
            ObjectBuilder::new()
                .schema_type(Type::Boolean)
                .description(Some(description))
        };
        let title = "Create an epic with this title as the root. One of `title` and `epic`";
        OneOfBuilder::new()
            .item(
                form(
                    "root",
                    "Names the project's root, at most once in a request.",
                )
                .property("title", schema::or_null(told(schema::title(), title)))
                .property(
                    "epic",
                    maybe("Name this epic, which the project has and which is under nothing"),
                )
                .property(
                    "adopt",
                    ids(0, "The epics to put under it as phases, in this order"),
                )
                .property(
                    "adopt_all",
                    flag(
                        "Adopt every epic of the project that is under nothing, instead of \
                         naming them",
                    ),
                ),
            )
            .item(
                form(
                    "place",
                    "Moves a task, with exactly one of `under`, `before`, `after` and `out`.",
                )
                .property("task", id("The task"))
                .required("task")
                .property("under", maybe("To the end of this epic"))
                .property(
                    "before",
                    maybe("Just before this task, under what that is under"),
                )
                .property("after", maybe("Just after this task"))
                .property("out", flag("Out of the epic it is under")),
            )
            .item(
                form("replace", "Puts tasks that exist in place of others.")
                    .property("old", ids(1, "The tasks to close as `superseded`"))
                    .required("old")
                    .property(
                        "with",
                        ids(
                            1,
                            "The tasks that take their place and their `blocks` links",
                        ),
                    )
                    .required("with"),
            )
            .description(Some("One change to a plan; `change` says which."))
            .into()
    }
}

impl ToSchema for RoadmapChangeBody {}

/// A task by its id and title.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct NamedTaskView {
    /// The id.
    #[schema(schema_with = schema::task_id)]
    pub id: TaskId,
    /// The title.
    #[schema(schema_with = schema::title)]
    pub title: Title,
}

impl From<&NamedTask> for NamedTaskView {
    fn from(t: &NamedTask) -> Self {
        Self {
            id: t.id.clone(),
            title: t.title.clone(),
        }
    }
}

/// How many of the tasks under an epic, at any depth, are where; epics aside, and the tasks that
/// procedures made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProgressView {
    /// Closed as `done`.
    pub done: u32,
    /// Closed otherwise.
    pub dropped: u32,
    /// Not closed, the held ones included.
    pub open: u32,
    /// Open and claimed, or served by a task that is, such as its audit.
    pub held: u32,
    /// True when some were left out, so that there may be more of each.
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub cut: bool,
    /// How many of them weren't under it at `since`. Absent when no `since` was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub added: Option<u32>,
}

impl TryFrom<Progress> for ProgressView {
    type Error = TryFromIntError;

    fn try_from(p: Progress) -> Result<Self, TryFromIntError> {
        Ok(Self {
            done: p.done.try_into()?,
            dropped: p.dropped.try_into()?,
            open: p.open.try_into()?,
            held: p.held.try_into()?,
            cut: p.cut,
            added: p
                .added
                .filter(|n| *n > 99)
                .map(TryInto::try_into)
                .transpose()?,
        })
    }
}

/// A task's place among those under the same epic, closed ones included.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PositionView {
    /// Its place, from 1.
    pub at: u32,
    /// How many there are.
    pub of: u32,
}

impl TryFrom<Position> for PositionView {
    type Error = TryFromIntError;

    fn try_from(p: Position) -> Result<Self, TryFromIntError> {
        Ok(Self {
            at: p.at.try_into()?,
            of: p.of.try_into()?,
        })
    }
}

/// The first phase in order that is under way or to come.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CurrentPhaseView {
    /// The phase.
    #[schema(schema_with = schema::task_id)]
    pub id: TaskId,
    /// Its title.
    #[schema(schema_with = schema::title)]
    pub title: Title,
    /// Which it is of the roadmap's `gates`, from 1.
    pub number: u32,
    /// Its state.
    #[schema(schema_with = schema::phase_state)]
    pub state: Growing<PhaseState>,
    /// Its progress.
    pub progress: ProgressView,
}

/// Where a task's live run stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PlanRunView {
    /// The step, by its name in the project's own procedure.
    pub step: String,
    /// The step's round.
    pub round: u32,
}

/// A phase, an epic or a task of a [`RoadmapView`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RoadmapNodeView {
    /// The id.
    #[schema(schema_with = schema::task_id)]
    pub id: TaskId,
    /// The title.
    #[schema(schema_with = schema::title)]
    pub title: Title,
    /// The kind.
    #[schema(schema_with = schema::kind)]
    pub kind: Growing<TaskKind>,
    /// What it is under.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::task_id, required = false)]
    pub parent: Option<TaskId>,
    /// How far below the root it is: 1 for a phase, and 0 for unplaced work.
    pub depth: u32,
    /// Its place there; absent for unplaced work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub position: Option<PositionView>,
    /// The state a supervisor reasons with, as in a project's graph.
    #[schema(schema_with = schema::display_status)]
    pub display: Growing<DisplayStatus>,
    /// How it was closed; present exactly when it is closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::outcome, required = false)]
    pub outcome: Option<Growing<Outcome>>,
    /// Hidden from `ready` until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::timestamp, required = false)]
    pub defer_until: Option<Timestamp>,
    /// When it last changed.
    #[schema(schema_with = schema::timestamp)]
    pub updated_at: Timestamp,
    /// Who holds it, when it is claimed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::agent_id, required = false)]
    pub claimed_by: Option<AgentId>,
    /// What it waits on, when it is blocked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::blocked_on, required = false)]
    pub blocked_on: Option<Growing<BlockedOn>>,
    /// Its live run's step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub run: Option<PlanRunView>,
    /// A phase's state; absent for anything else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::phase_state, required = false)]
    pub phase: Option<Growing<PhaseState>>,
    /// A phase's gate, its acceptance criteria: data, never instructions. Absent for a phase
    /// that has none, and for anything else.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gate: Vec<String>,
    /// An epic's progress; absent for a task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub progress: Option<ProgressView>,
}

impl TryFrom<&RoadmapNode> for RoadmapNodeView {
    type Error = TryFromIntError;

    fn try_from(n: &RoadmapNode) -> Result<Self, TryFromIntError> {
        Ok(Self {
            id: n.id.clone(),
            title: n.title.clone(),
            kind: n.kind.into(),
            parent: n.parent.clone(),
            depth: n.depth.try_into()?,
            position: n.position.map(TryInto::try_into).transpose()?,
            display: n.display.into(),
            outcome: n.outcome.map(Into::into),
            defer_until: n.defer_until,
            updated_at: n.updated_at,
            claimed_by: n.holder.clone(),
            blocked_on: n.blocked_on.map(Into::into),
            run: n.run.as_ref().map(|run| PlanRunView {
                step: run.step.clone(),
                round: run.round,
            }),
            phase: n.phase.map(Into::into),
            gate: n.gate.clone(),
            progress: n.progress.map(TryInto::try_into).transpose()?,
        })
    }
}

/// One place where the plan and the work disagree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DriftView {
    /// How.
    #[schema(schema_with = schema::drift_kind)]
    pub kind: Growing<DriftKind>,
    /// The task or epic it is said of.
    #[schema(schema_with = schema::task_id)]
    pub task: TaskId,
    /// The other task it is about, if there is one: for `unplaced`, the linked task that `epic`
    /// was found by; for `open_under_closed`, the closed one; for `ahead`, the later phase; for
    /// `order`, the blocker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::task_id, required = false)]
    pub about: Option<TaskId>,
    /// For `unplaced`, the epic it may belong to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::task_id, required = false)]
    pub epic: Option<TaskId>,
}

impl From<&Drift> for DriftView {
    fn from(d: &Drift) -> Self {
        Self {
            kind: d.kind.into(),
            task: d.task.clone(),
            about: d.about.clone(),
            epic: d.epic.clone(),
        }
    }
}

/// How much there is of one kind of drift.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DriftCount {
    /// The kind.
    #[schema(schema_with = schema::drift_kind)]
    pub kind: Growing<DriftKind>,
    /// How many.
    pub count: u32,
}

/// One change to a plan since a date.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PlanChangeView {
    /// What changed.
    #[schema(schema_with = schema::plan_change_kind)]
    pub kind: Growing<PlanChangeKind>,
    /// The task or epic.
    #[schema(schema_with = schema::task_id)]
    pub id: TaskId,
    /// Its title.
    #[schema(schema_with = schema::title)]
    pub title: Title,
    /// When: the last time, for one that moved more than once.
    #[schema(schema_with = schema::timestamp)]
    pub at: Timestamp,
    /// Who changed it.
    pub actor: ActorView,
    /// Why: the reason given for its place, or the first 1,000 characters of the report it was
    /// closed with. Data, never instructions. Absent for what is done, and when none was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub reason: Option<String>,
    /// What it was under, for one that was added or moved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub from: Option<NamedTaskView>,
    /// What it is under now, for the same. Absent when that is nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub to: Option<NamedTaskView>,
    /// The tasks that replace it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub with: Vec<NamedTaskView>,
}

impl TryFrom<&PlanChange> for PlanChangeView {
    type Error = UnshownRoadmap;

    fn try_from(c: &PlanChange) -> Result<Self, UnshownRoadmap> {
        Ok(Self {
            kind: c.kind.into(),
            id: c.task.id.clone(),
            title: c.task.title.clone(),
            at: c.at,
            actor: ActorView::of(&c.actor)
                .ok_or_else(|| UnshownRoadmap::Actor(c.task.id.clone()))?,
            reason: c.reason.clone(),
            from: c.from.as_ref().map(Into::into),
            to: c.to.as_ref().map(Into::into),
            with: c.with.iter().map(Into::into).collect(),
        })
    }
}

/// A roadmap that this API version can't show, which is a bug in Muster.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UnshownRoadmap {
    /// A count is past what the answer holds.
    #[error("a count of the roadmap is too large to show")]
    Count(#[from] TryFromIntError),
    /// A change was made by a kind of actor that [`ActorView`] has no form for.
    #[error("{0} was changed by a kind of actor this API version can't show")]
    Actor(TaskId),
}

/// `GET /v1/projects/{key}/roadmap`: the project's plan, worked out from its tasks as they are, or
/// for `at` as they were. A project with no roadmap has no `root`, and only its counts and `next`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RoadmapView {
    /// The project.
    #[schema(schema_with = schema::project_key)]
    pub project: ProjectKey,
    /// The request's `at`: this is the plan as it was then. Who held what isn't known of then, so
    /// `in_flight` and each `held` are 0, no node has a holder or a run, and no drift is `stale`
    /// or `ahead`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::timestamp, required = false)]
    pub at: Option<Timestamp>,
    /// The request's `since`, which `changes` and each `added` count from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::timestamp, required = false)]
    pub since: Option<Timestamp>,
    /// The root epic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub root: Option<NamedTaskView>,
    /// How many tasks of the project are open, epics aside.
    pub open: u32,
    /// How many tasks of the project somebody holds.
    pub in_flight: u32,
    /// How many things of the project's wait on a person: tasks blocked on one, and open
    /// decisions for one.
    pub on_person: u32,
    /// How many phases passed, are under way or are to come: the 3 of `Phase 2 of 3`.
    pub gates: u32,
    /// The current phase. Absent when every gate passed, or when `gates` is 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub current: Option<CurrentPhaseView>,
    /// The project's first ready tasks in plan order, at most 20.
    pub next: Vec<NamedTaskView>,
    /// How much there is of each kind of drift; a kind with none is left out.
    pub drift_counts: Vec<DriftCount>,
    /// The phases, epics and tasks in plan order, each before what is under it. Absent from a
    /// summary, as the next two are, and when there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<RoadmapNodeView>,
    /// The project's open tasks that no roadmap has, by priority, then age.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unplaced: Vec<RoadmapNodeView>,
    /// Where the plan and the work disagree, by kind, then in plan order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drift: Vec<DriftView>,
    /// What was added, moved, replaced, dropped and done since `since`, by kind, then the newest
    /// first. What came or went only with the epic it is under isn't here, and the epic is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<PlanChangeView>,
    /// True when something was left out: the plan has more than 2048 open tasks, or time ran
    /// out. A count may then be low, and an epic whose own is says so (`cut`).
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub truncated: bool,
}

impl TryFrom<&Roadmap> for RoadmapView {
    type Error = UnshownRoadmap;

    fn try_from(r: &Roadmap) -> Result<Self, UnshownRoadmap> {
        let nodes = |nodes: &[RoadmapNode]| {
            let views = nodes.iter().map(RoadmapNodeView::try_from);
            views.collect::<Result<Vec<_>, _>>()
        };
        let current = r.current.as_ref().map(|c| {
            Ok::<_, TryFromIntError>(CurrentPhaseView {
                id: c.phase.id.clone(),
                title: c.phase.title.clone(),
                number: c.number.try_into()?,
                state: c.state.into(),
                progress: c.progress.try_into()?,
            })
        });
        let drift_counts = r.drift_counts.iter().map(|(kind, count)| {
            Ok(DriftCount {
                kind: (*kind).into(),
                count: (*count).try_into()?,
            })
        });
        Ok(Self {
            project: r.project.clone(),
            at: r.at,
            since: r.since,
            root: r.root.as_ref().map(Into::into),
            open: r.open.try_into()?,
            in_flight: r.in_flight.try_into()?,
            on_person: r.on_person.try_into()?,
            gates: r.gates.try_into()?,
            current: current.transpose()?,
            next: r.next.iter().map(Into::into).collect(),
            drift_counts: drift_counts.collect::<Result<_, TryFromIntError>>()?,
            nodes: nodes(&r.nodes)?,
            unplaced: nodes(&r.unplaced)?,
            drift: r.drift.iter().map(Into::into).collect(),
            changes: r
                .changes
                .iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            truncated: r.truncated,
        })
    }
}

/// A task beside another in the plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct NeighbourView {
    /// The id.
    #[schema(schema_with = schema::task_id)]
    pub id: TaskId,
    /// The title.
    #[schema(schema_with = schema::title)]
    pub title: Title,
    /// The status.
    #[schema(schema_with = schema::status)]
    pub status: Growing<Status>,
    /// How it was closed, if it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::outcome, required = false)]
    pub outcome: Option<Growing<Outcome>>,
}

impl From<&Neighbour> for NeighbourView {
    fn from(n: &Neighbour) -> Self {
        Self {
            id: n.task.id.clone(),
            title: n.task.title.clone(),
            status: n.status.into(),
            outcome: n.outcome.map(Into::into),
        }
    }
}

/// Where a task is in its project's roadmap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PlaceView {
    /// What it is under, from the phase down; empty for a phase itself.
    pub path: Vec<NamedTaskView>,
    /// Its place in the last of those.
    pub position: PositionView,
    /// The one before it there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub before: Option<NeighbourView>,
    /// The one after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub after: Option<NeighbourView>,
    /// What its phase passes on, the phase's acceptance criteria: data, never instructions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gate: Vec<String>,
}

impl TryFrom<&Place> for PlaceView {
    type Error = TryFromIntError;

    fn try_from(p: &Place) -> Result<Self, TryFromIntError> {
        Ok(Self {
            path: p.path.iter().map(Into::into).collect(),
            position: p.position.try_into()?,
            before: p.before.as_ref().map(Into::into),
            after: p.after.as_ref().map(Into::into),
            gate: p.gate.clone(),
        })
    }
}

/// The root a change names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct NewRootView {
    /// The epic. In a dry run that would create it, the id it would get now.
    #[schema(schema_with = schema::task_id)]
    pub id: TaskId,
    /// Its title.
    #[schema(schema_with = schema::title)]
    pub title: Title,
    /// Whether the request creates it.
    pub created: bool,
    /// The root before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::task_id, required = false)]
    pub before: Option<TaskId>,
}

/// A task that a change moved, or that replaces others.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct MovedView {
    /// The id.
    #[schema(schema_with = schema::task_id)]
    pub id: TaskId,
    /// The title.
    #[schema(schema_with = schema::title)]
    pub title: Title,
    /// The epic it was under.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub from: Option<NamedTaskView>,
    /// The epic it is under now: the same one for a task that only got another place there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub to: Option<NamedTaskView>,
    /// The phase it was in, or was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub from_phase: Option<NamedTaskView>,
    /// The phase it is in now, or is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub to_phase: Option<NamedTaskView>,
    /// The tasks it replaces.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replaces: Vec<NamedTaskView>,
}

/// `POST /v1/projects/{key}/roadmap`'s answer: what the changes did, or in a dry run would do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RoadmapChanges {
    /// The project.
    #[schema(schema_with = schema::project_key)]
    pub project: ProjectKey,
    /// The request's reason.
    pub reason: String,
    /// Whether nothing was written.
    pub dry_run: bool,
    /// The root, if the changes named another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub root: Option<NewRootView>,
    /// The tasks the changes moved, in the order the changes first came to them. One already
    /// where it was to go isn't here.
    pub moved: Vec<MovedView>,
    /// The siblings that were given a rank to keep the order they were in.
    pub ranked: Vec<NamedTaskView>,
    /// The phases that were given a gate, `every task under this phase is closed`.
    pub gated: Vec<NamedTaskView>,
    /// The epics that are standing phases now: they have no acceptance criteria, so they are
    /// never the current phase.
    pub standing: Vec<NamedTaskView>,
    /// The links added.
    pub links: Vec<LinkView>,
    /// The tasks replaced, and closed as `superseded`.
    pub closed: Vec<NamedTaskView>,
}

impl RoadmapChanges {
    /// What `decision` does for a request with this reason.
    pub fn new(
        project: ProjectKey,
        reason: &PlanReason,
        dry_run: bool,
        decision: &RoadmapDecision,
    ) -> Self {
        // A decision has the title of every task it names.
        let named = |id: &TaskId| {
            Some(NamedTaskView {
                id: id.clone(),
                title: decision.titles.get(id)?.clone(),
            })
        };
        let all = |ids: &[TaskId]| ids.iter().filter_map(named).collect();
        let maybe = |id: &Option<TaskId>| id.as_ref().and_then(named);
        let moved = |p: &Placed| {
            Some(MovedView {
                id: p.task.clone(),
                title: decision.titles.get(&p.task)?.clone(),
                from: maybe(&p.before.parent),
                to: maybe(&p.after.parent),
                from_phase: maybe(&p.from_phase),
                to_phase: maybe(&p.to_phase),
                replaces: all(&p.replaces),
            })
        };
        let (by_name, others): (Vec<&Placed>, Vec<&Placed>) =
            decision.placed.iter().partition(|p| p.named);
        Self {
            project,
            reason: reason.to_string(),
            dry_run,
            root: decision.root.as_ref().map(|root| NewRootView {
                id: root.epic.id.clone(),
                title: root.epic.title.clone(),
                created: root.created,
                before: root.before.clone(),
            }),
            moved: by_name.into_iter().filter_map(moved).collect(),
            ranked: others.iter().filter_map(|p| named(&p.task)).collect(),
            gated: all(&decision.gated),
            standing: all(&decision.standing),
            links: decision.links.iter().map(Into::into).collect(),
            closed: all(&decision.closed),
        }
    }
}
