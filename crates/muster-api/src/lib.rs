#![doc = include_str!("../README.md")]

mod beads;
mod body;
mod growing;
mod machine;
mod operation;
mod problem;
mod procedure;
pub use procedure::*;
mod response;
mod roadmap;
mod schema;
mod version;
mod view;

/// Maximum size of one uncompressed Muster import file, in bytes.
pub const MAX_IMPORT_BYTES: usize = 16 << 20;

/// Maximum size of one uncompressed Markdown plan to import, in bytes. An outline of small
/// items takes `musterd` about 80 times the plan's size.
pub const MAX_PLAN_BYTES: usize = 1 << 20;

pub use beads::{BeadsComment, BeadsDependency, BeadsIssue};
pub use body::{
    BlockBody, ClaimBody, CloseBody, CreateProjectBody, CreateTaskBody, DeferBody, EditTaskBody,
    ImportFormat, LinkBody, MapRepoBody, MarkReadBody, NextClaimBody, NoteBody, PushBody,
    ReleaseBody, RenewBody, ReopenBody, SubscribeBody, TokenAndForce,
};
pub use growing::Growing;
pub use machine::{
    GpuBody, GpuView, MachineList, MachineReport, MachineSampleView, MachineView, MachinesParams,
};
pub use muster_core::{
    GRAPH_MAX_LINKS, GRAPH_MAX_TASKS, PROJECT_GRAPH_MAX_HOPS, PROJECT_GRAPH_MAX_LINKS,
    PROJECT_GRAPH_MAX_TASKS,
};
pub use operation::{Method, OPERATIONS, Operation};
pub use problem::{NotAProblem, Problem, ProblemError};
pub use response::{
    AgentList, AgentsParams, CheckLevel, CheckResult, ClaimResponse, DoctorCheck, DoctorReport,
    EventPage, EventsParams, ExportLine, Graph, GraphParams, GraphTask, ImportParams, ImportReport,
    InboxPage, InboxParams, InboxPosition, ListParams, MAX_HISTORY, MAX_TASKS, NoticeBatch,
    ProjectGraph, ProjectGraphParams, ProjectGraphTask, ProjectList, PushView, ReadyParams,
    RenewResponse, SearchHitView, SearchParams, SearchResults, ServerStatus, ShowParams,
    StreamItem, SubscriptionList, SubtaskCounts, TaskDetail, TaskLimitExceeded, TaskList,
    UnsubscribeParams, check_task_limit,
};
pub use roadmap::{
    CurrentPhaseView, DriftCount, DriftView, MovedView, NamedTaskView, NeighbourView, NewRootView,
    PickOrder, PlaceView, PlanChangeView, PlanRunView, PositionView, ProgressView, RoadmapBody,
    RoadmapBodyError, RoadmapChangeBody, RoadmapChanges, RoadmapNodeView, RoadmapParams,
    RoadmapView, UnshownRoadmap,
};
pub use version::{CliVersion, cli_too_old};
pub use view::{
    ActorView, AgentView, BlockedView, ClaimView, CreatedTaskView, HealthView, HistoryView,
    LastClaimView, LinkView, NoteView, NoticeView, ProjectView, RepoView, SimilarTaskView,
    SubscriptionView, TaskShape, TaskView, UnknownActor,
};

use utoipa::OpenApi;
use utoipa::openapi::OpenApiVersion;

/// The API's major version: the `/v1` prefix. Breaking changes need a new one (ADR 0002).
pub const API_VERSION: u16 = 1;

/// Response header carrying the API version.
pub const HEADER_API_VERSION: &str = "Muster-API-Version";
/// Response header carrying the database schema version.
pub const HEADER_SCHEMA_VERSION: &str = "Muster-Schema-Version";
/// Response header carrying the oldest CLI version the server supports; an older CLI
/// exits 7.
pub const HEADER_MIN_CLI_VERSION: &str = "Muster-Min-CLI-Version";
/// Request header carrying the CLI's version. `musterd` refuses one older than its
/// `Muster-Min-CLI-Version` before it reads or writes anything (426, exit 7).
pub const HEADER_CLI_VERSION: &str = "Muster-CLI-Version";
/// Request header carrying a write's idempotency key: a Structured Field String, so
/// its value is quoted (IETF draft -09).
pub const HEADER_IDEMPOTENCY_KEY: &str = "Idempotency-Key";
/// Request header naming the agent, `machine:name`, whose machine must be the
/// token's. The CLI takes the name from `--agent`, then `MUSTER_AGENT`, then `human`.
pub const HEADER_AGENT: &str = "Muster-Agent";
/// Request header carrying the agent's kind: `claude`, `codex`, `agy`, `human` or `other`. An
/// agent that sends none is recorded as `human` if its name is `human`, else as `other`.
pub const HEADER_AGENT_KIND: &str = "Muster-Agent-Kind";
/// Request header carrying the model the agent runs, if it reports one. Free text, at most
/// [`MAX_AGENT_MODEL_LEN`] bytes.
pub const HEADER_AGENT_MODEL: &str = "Muster-Agent-Model";
/// Request header naming what started the agent: `rex-agent`, `muster-run`, or another
/// launcher's own name. Free text, at most [`MAX_AGENT_LAUNCHER_LEN`] bytes.
pub const HEADER_AGENT_LAUNCHER: &str = "Muster-Agent-Launcher";
/// Request header carrying the launcher's id for the agent's run, such as a `rex-agent`
/// run's name. Free text, at most [`MAX_AGENT_RUN_LEN`] bytes.
pub const HEADER_AGENT_RUN: &str = "Muster-Agent-Run";
/// Request header naming the agent that orchestrates this one, `machine:name`, on any
/// machine: the one whose `rex-agent spawn` started it. Only what the launcher reports, so it
/// grants nothing. Recorded with the agent, whether or not Muster knows the agent it names.
pub const HEADER_AGENT_ORCHESTRATOR: &str = "Muster-Agent-Orchestrator";
/// Request header that makes a read passive: `Muster-Agent-Passive: true` on a `GET`
/// leaves the agent's record as it was (it is neither recorded nor its `last_seen`, kind,
/// model, launcher, run or orchestrator rewritten, nor its retirement cleared), so a view can read as
/// `<machine>:human` without making the human look present. Only `true` is a value, and
/// only a `GET` (or `HEAD`) may carry it: any other method with it is refused (exit 1).
pub const HEADER_AGENT_PASSIVE: &str = "Muster-Agent-Passive";
/// The longest `Muster-Agent-Model`, in bytes, as long as the longest idempotency key.
pub const MAX_AGENT_MODEL_LEN: usize = 128;
/// The longest `Muster-Agent-Launcher`, in bytes, as long as the longest idempotency key.
pub const MAX_AGENT_LAUNCHER_LEN: usize = 128;
/// The longest `Muster-Agent-Run`, in bytes: room for a run name or an id, never a body.
pub const MAX_AGENT_RUN_LEN: usize = 256;
/// The media type of problem details.
pub const PROBLEM_JSON: &str = "application/problem+json";
/// The OpenAPI version the contract is written in (decision 12 of Gate A).
pub const OPENAPI_VERSION: &str = "3.2.0";
/// The most agents `muster_inbox_unread` in `/metrics` names individually; the rest are
/// summed under [`INBOX_UNREAD_OTHER_LABEL`].
pub const INBOX_UNREAD_SERIES_LIMIT: usize = 50;
/// The `agent` label value in `muster_inbox_unread` holding the sum of every inbox beyond
/// [`INBOX_UNREAD_SERIES_LIMIT`]. No real agent id can equal it, since every id contains `:`.
pub const INBOX_UNREAD_OTHER_LABEL: &str = "other";

/// The schemas of every `/v1` type. Paths are added by `musterd`'s routes (D2) and
/// written out by `cargo xtask openapi` (D4).
#[derive(OpenApi)]
#[openapi(components(schemas(
    FieldValue,
    StartBody,
    SpawnBody,
    StepBody,
    ProcedureBody,
    StartView,
    SpawnView,
    StepView,
    DefinitionView,
    ProcedureView,
    ProcedureList,
    StartProcedureBody,
    DetachProcedureBody,
    ReportStepBody,
    RaiseDecisionBody,
    AnswerDecisionBody,
    DecisionView,
    EvidenceView,
    RunView,
    ServesView,
    GateView,
    RunSummary,
    RunList,
    RoadmapBody,
    RoadmapChangeBody,
    RoadmapView,
    RoadmapNodeView,
    RoadmapChanges,
    CurrentPhaseView,
    DriftCount,
    DriftView,
    MovedView,
    NamedTaskView,
    NeighbourView,
    NewRootView,
    PickOrder,
    PlaceView,
    PlanRunView,
    PositionView,
    ProgressView,
    TaskShape,
    TaskView,
    CreatedTaskView,
    SimilarTaskView,
    ClaimView,
    LastClaimView,
    BlockedView,
    LinkView,
    NoteView,
    ActorView,
    HistoryView,
    RepoView,
    ProjectView,
    SubscriptionView,
    AgentView,
    NoticeView,
    HealthView,
    CreateTaskBody,
    EditTaskBody,
    ClaimBody,
    NextClaimBody,
    RenewBody,
    ReleaseBody,
    CloseBody,
    BlockBody,
    ReopenBody,
    DeferBody,
    LinkBody,
    NoteBody,
    CreateProjectBody,
    MapRepoBody,
    SubscribeBody,
    MarkReadBody,
    PushBody,
    ImportFormat,
    BeadsIssue,
    BeadsDependency,
    BeadsComment,
    TaskList,
    SearchResults,
    SearchHitView,
    TaskDetail,
    Graph,
    GraphTask,
    ProjectGraph,
    ProjectGraphTask,
    SubtaskCounts,
    EventPage,
    StreamItem,
    ClaimResponse,
    RenewResponse,
    ProjectList,
    SubscriptionList,
    AgentList,
    MachineReport,
    GpuBody,
    MachineSampleView,
    GpuView,
    MachineView,
    MachineList,
    ImportReport,
    ExportLine,
    ServerStatus,
    CheckLevel,
    DoctorCheck,
    CheckResult,
    DoctorReport,
    InboxPage,
    InboxPosition,
    PushView,
    NoticeBatch,
    problem::ProblemWire,
)))]
struct Schemas;

/// The OpenAPI 3.2.0 document of `/v1`'s schemas (`OpenApiVersion::Version32`;
/// utoipa 6 writes 3.1.0 unless told).
pub fn openapi() -> utoipa::openapi::OpenApi {
    let mut doc = Schemas::openapi();
    doc.openapi = OpenApiVersion::Version32;
    doc.info.title = "Muster".into();
    doc.info.version = format!("{API_VERSION}");
    doc
}

#[cfg(test)]
mod tests;
