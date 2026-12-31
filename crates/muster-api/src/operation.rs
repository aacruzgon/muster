//! Every `/v1` operation: its method, path, `operationId`, the CLI command it serves,
//! and its body and response types. `musterd`'s routes (roadmap D2) and the CLI's
//! client (C2) both follow this table, and the generated `openapi.yaml` (D4) is
//! checked against it.

use utoipa::IntoParams;
use utoipa::openapi::path::{Parameter, ParameterIn};

use crate::{
    AgentsParams, EventsParams, GraphParams, ImportParams, InboxParams, ListParams, MachinesParams,
    ProjectGraphParams, ReadyParams, SearchParams, ShowParams, UnsubscribeParams,
};

/// An HTTP method `/v1` uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Method {
    /// A read.
    Get,
    /// A write that creates or acts.
    Post,
    /// A write that changes fields.
    Patch,
    /// A write that removes.
    Delete,
}

/// One `/v1` operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Operation {
    /// The `operationId`, named for the CLI command it serves.
    pub id: &'static str,
    /// The method.
    pub method: Method,
    /// The path, under `/v1`.
    pub path: &'static str,
    /// The CLI command.
    pub command: &'static str,
    /// The request body's type, if any.
    pub body: Option<&'static str>,
    /// The success response's type, if any (`204 No Content` otherwise).
    pub response: Option<&'static str>,
}

impl Operation {
    /// Whether the operation writes, and so takes an `Idempotency-Key`.
    pub const fn writes(&self) -> bool {
        !matches!(self.method, Method::Get)
    }

    /// The query parameters the operation reads, as the document declares them: those
    /// of its `*Params` type, or none.
    pub fn query_parameters(&self) -> Vec<Parameter> {
        QUERIES
            .iter()
            .find(|(id, _)| *id == self.id)
            .map_or_else(Vec::new, |(_, params)| params())
    }
}

/// The parameters of a `*Params` type, in the query.
fn query<P: IntoParams>() -> Vec<Parameter> {
    P::into_params(|| Some(ParameterIn::Query))
}

/// What gives an operation's query parameters.
type Query = fn() -> Vec<Parameter>;

/// Each operation that reads a query, and its parameters.
pub(crate) const QUERIES: &[(&str, Query)] = &[
    ("readyTasks", query::<ReadyParams>),
    ("exportTasks", query::<crate::ExportParams>),
    ("listRuns", query::<crate::RunsParams>),
    ("getProcedure", query::<crate::ProcedureParams>),
    ("listTasks", query::<ListParams>),
    ("searchTasks", query::<SearchParams>),
    ("showTask", query::<ShowParams>),
    ("graphTask", query::<GraphParams>),
    ("graphProject", query::<ProjectGraphParams>),
    ("getRoadmap", query::<crate::RoadmapParams>),
    ("listEvents", query::<EventsParams>),
    ("importTasks", query::<ImportParams>),
    ("unsubscribe", query::<UnsubscribeParams>),
    ("listInbox", query::<InboxParams>),
    ("listAgents", query::<AgentsParams>),
    ("listMachines", query::<MachinesParams>),
];

const fn op(
    id: &'static str,
    method: Method,
    path: &'static str,
    command: &'static str,
    body: Option<&'static str>,
    response: Option<&'static str>,
) -> Operation {
    Operation {
        id,
        method,
        path,
        command,
        body,
        response,
    }
}

use Method::{Delete, Get, Patch, Post};

/// Every `/v1` operation.
pub const OPERATIONS: &[Operation] = &[
    op(
        "defineProcedure",
        Post,
        "/projects/{key}/procedures",
        "procedure define",
        Some("ProcedureBody"),
        Some("ProcedureView"),
    ),
    op(
        "listProcedures",
        Get,
        "/projects/{key}/procedures",
        "procedure list",
        None,
        Some("ProcedureList"),
    ),
    op(
        "getProcedure",
        Get,
        "/projects/{key}/procedures/{name}",
        "procedure show",
        None,
        Some("ProcedureView"),
    ),
    op(
        "startProcedure",
        Post,
        "/tasks/{id}/procedure",
        "procedure start",
        Some("StartProcedureBody"),
        Some("TaskView"),
    ),
    op(
        "detachProcedure",
        Post,
        "/tasks/{id}/procedure/detach",
        "procedure detach",
        Some("DetachProcedureBody"),
        Some("TaskView"),
    ),
    op(
        "reportStep",
        Post,
        "/tasks/{id}/procedure/steps/{step}",
        "step",
        Some("ReportStepBody"),
        Some("TaskView"),
    ),
    op(
        "checkGate",
        Get,
        "/tasks/{id}/procedure/gate/{step}",
        "procedure gate",
        None,
        Some("GateView"),
    ),
    op(
        "raiseDecision",
        Post,
        "/tasks/{id}/decisions",
        "decision raise",
        Some("RaiseDecisionBody"),
        Some("DecisionView"),
    ),
    op(
        "answerDecision",
        Post,
        "/tasks/{id}/decisions/{n}",
        "decision answer",
        Some("AnswerDecisionBody"),
        Some("DecisionView"),
    ),
    op(
        "listRuns",
        Get,
        "/runs",
        "procedure list --runs",
        None,
        Some("RunList"),
    ),
    op("readyTasks", Get, "/ready", "ready", None, Some("TaskList")),
    op("listTasks", Get, "/tasks", "list", None, Some("TaskList")),
    op(
        "searchTasks",
        Get,
        "/search",
        "search",
        None,
        Some("SearchResults"),
    ),
    op(
        "showTask",
        Get,
        "/tasks/{id}",
        "show",
        None,
        Some("TaskDetail"),
    ),
    op(
        "graphTask",
        Get,
        "/tasks/{id}/graph",
        "graph",
        None,
        Some("Graph"),
    ),
    op(
        "createTask",
        Post,
        "/tasks",
        "create",
        Some("CreateTaskBody"),
        Some("CreatedTaskView"),
    ),
    op(
        "editTask",
        Patch,
        "/tasks/{id}",
        "edit",
        Some("EditTaskBody"),
        Some("TaskView"),
    ),
    op(
        "linkTask",
        Post,
        "/tasks/{id}/links",
        "link",
        Some("LinkBody"),
        Some("LinkView"),
    ),
    op(
        "unlinkTask",
        Delete,
        "/tasks/{id}/links/{kind}/{to}",
        "unlink",
        None,
        None,
    ),
    op(
        "claimTask",
        Post,
        "/tasks/{id}/claim",
        "claim",
        Some("ClaimBody"),
        Some("ClaimResponse"),
    ),
    op(
        "claimNext",
        Post,
        "/claims",
        "claim",
        Some("NextClaimBody"),
        Some("ClaimResponse"),
    ),
    op(
        "renewTask",
        Post,
        "/tasks/{id}/renew",
        "renew",
        Some("RenewBody"),
        Some("RenewResponse"),
    ),
    op(
        "releaseTask",
        Post,
        "/tasks/{id}/release",
        "release",
        Some("ReleaseBody"),
        Some("TaskView"),
    ),
    op(
        "closeTask",
        Post,
        "/tasks/{id}/close",
        "close",
        Some("CloseBody"),
        Some("TaskView"),
    ),
    op(
        "blockTask",
        Post,
        "/tasks/{id}/block",
        "block",
        Some("BlockBody"),
        Some("TaskView"),
    ),
    op(
        "unblockTask",
        Post,
        "/tasks/{id}/unblock",
        "unblock",
        None,
        Some("TaskView"),
    ),
    op(
        "reopenTask",
        Post,
        "/tasks/{id}/reopen",
        "reopen",
        Some("ReopenBody"),
        Some("TaskView"),
    ),
    op(
        "deferTask",
        Post,
        "/tasks/{id}/defer",
        "defer",
        Some("DeferBody"),
        Some("TaskView"),
    ),
    op(
        "addNote",
        Post,
        "/tasks/{id}/notes",
        "note",
        Some("NoteBody"),
        Some("NoteView"),
    ),
    op(
        "listEvents",
        Get,
        "/events",
        "show --events",
        None,
        Some("EventPage"),
    ),
    op(
        "streamEvents",
        Get,
        "/stream",
        "watch",
        None,
        Some("StreamItem"),
    ),
    op(
        "listProjects",
        Get,
        "/projects",
        "project list",
        None,
        Some("ProjectList"),
    ),
    op(
        "addProject",
        Post,
        "/projects",
        "project add",
        Some("CreateProjectBody"),
        Some("ProjectView"),
    ),
    op(
        "graphProject",
        Get,
        "/projects/{key}/graph",
        "project graph",
        None,
        Some("ProjectGraph"),
    ),
    op(
        "getRoadmap",
        Get,
        "/projects/{key}/roadmap",
        "roadmap",
        None,
        Some("RoadmapView"),
    ),
    op(
        "changeRoadmap",
        Post,
        "/projects/{key}/roadmap",
        "roadmap apply",
        Some("RoadmapBody"),
        Some("RoadmapChanges"),
    ),
    op(
        "mapRepo",
        Post,
        "/projects/{key}/repos",
        "project map",
        Some("MapRepoBody"),
        Some("ProjectView"),
    ),
    op(
        "subscribe",
        Post,
        "/subscriptions",
        "watch",
        Some("SubscribeBody"),
        Some("SubscriptionView"),
    ),
    op(
        "listSubscriptions",
        Get,
        "/subscriptions",
        "watch --show",
        None,
        Some("SubscriptionList"),
    ),
    op(
        "unsubscribe",
        Delete,
        "/subscriptions",
        "watch --off",
        None,
        None,
    ),
    op("listInbox", Get, "/inbox", "inbox", None, Some("InboxPage")),
    op(
        "markInboxRead",
        Post,
        "/inbox/read",
        "inbox",
        Some("MarkReadBody"),
        Some("InboxPosition"),
    ),
    op(
        "getPush",
        Get,
        "/push",
        "push --show",
        None,
        Some("PushView"),
    ),
    op(
        "setPush",
        Post,
        "/push",
        "push",
        Some("PushBody"),
        Some("PushView"),
    ),
    op("clearPush", Delete, "/push", "push --off", None, None),
    op(
        "listAgents",
        Get,
        "/agents",
        "agents",
        None,
        Some("AgentList"),
    ),
    op(
        "reportMachine",
        Post,
        "/machines",
        "host report",
        Some("MachineReport"),
        Some("MachineView"),
    ),
    op(
        "listMachines",
        Get,
        "/machines",
        "host list",
        None,
        Some("MachineList"),
    ),
    op(
        "importTasks",
        Post,
        "/import",
        "import",
        Some("ExportLine"),
        Some("ImportReport"),
    ),
    op(
        "exportTasks",
        Get,
        "/export",
        "export",
        None,
        Some("ExportLine"),
    ),
    op(
        "serverStatus",
        Get,
        "/status",
        "status",
        None,
        Some("ServerStatus"),
    ),
    op(
        "doctor",
        Get,
        "/doctor",
        "doctor",
        None,
        Some("DoctorReport"),
    ),
];
