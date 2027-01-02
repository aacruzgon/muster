//! Schemas for the `muster-core` types the API carries. `muster-core` doesn't depend
//! on utoipa (rule 1), so each of its types is described here once, and every enum's
//! values are taken from the core type's own serde names, so they can't drift.

use serde::Serialize;
use serde_json::Value;
use utoipa::openapi::schema::{
    ArrayBuilder, Object, ObjectBuilder, OneOfBuilder, Schema, SchemaType, Type,
};
use utoipa::openapi::{KnownFormat, RefOr, SchemaFormat};
use utoipa::{PartialSchema, ToSchema};

use muster_core::{
    AgentKind, BlockedOn, ClaimEnd, ClaimMode, DisplayStatus, DriftKind, EventVerb, LinkKind,
    MemoryLevel, NoteKind, NoteSource, NoticeKind, Outcome, PhaseState, PlanChangeKind, PlanReason,
    ProjectName, Rank, RenewMode, Repeat, SearchField, Status, SystemActor, TaskKind,
};

/// The wire names of `values`, in order.
pub(crate) fn names<T: Serialize>(values: &[T]) -> Vec<String> {
    values
        .iter()
        .filter_map(|v| match serde_json::to_value(v) {
            Ok(serde_json::Value::String(s)) => Some(s),
            _ => None,
        })
        .collect()
}

fn one_of<T: Serialize>(values: &[T], description: &str) -> Object {
    ObjectBuilder::new()
        .schema_type(Type::String)
        .enum_values(Some(names(values)))
        .description(Some(description))
        .build()
}

fn text(description: &str, pattern: Option<&str>) -> Object {
    ObjectBuilder::new()
        .schema_type(Type::String)
        .pattern(pattern)
        .description(Some(description))
        .build()
}

/// Every task status.
pub(crate) const STATUSES: [Status; 4] = [
    Status::Open,
    Status::InProgress,
    Status::Blocked,
    Status::Closed,
];
/// Every display status.
pub(crate) const DISPLAY_STATUSES: [DisplayStatus; 7] = DisplayStatus::ALL;
/// Every task kind.
pub(crate) const KINDS: [TaskKind; 5] = [
    TaskKind::Task,
    TaskKind::Bug,
    TaskKind::Epic,
    TaskKind::Chore,
    TaskKind::Question,
];
/// Every outcome.
pub(crate) const OUTCOMES: [Outcome; 4] = [
    Outcome::Done,
    Outcome::Wontfix,
    Outcome::Duplicate,
    Outcome::Superseded,
];
/// Everything a blocked task can wait on.
pub(crate) const BLOCKED_ON: [BlockedOn; 3] =
    [BlockedOn::Person, BlockedOn::Task, BlockedOn::External];
/// Every edge kind.
pub(crate) const LINK_KINDS: [LinkKind; 4] = [
    LinkKind::Blocks,
    LinkKind::ParentOf,
    LinkKind::RelatesTo,
    LinkKind::Duplicates,
];
/// Every note kind.
pub(crate) const NOTE_KINDS: [NoteKind; 6] = NoteKind::ALL;
/// Every notice kind.
pub(crate) const NOTICE_KINDS: [NoticeKind; 15] = NoticeKind::ALL;
/// The notice kinds a subscription may name.
pub(crate) const SUBSCRIBER_KINDS: [NoticeKind; 10] = NoticeKind::SUBSCRIBER;
/// Every event verb.
pub(crate) const EVENT_VERBS: [EventVerb; 25] = EventVerb::ALL;
/// Everywhere a search can match, in the order `matched` lists them.
pub(crate) const SEARCH_FIELDS: [SearchField; 3] =
    [SearchField::Title, SearchField::Body, SearchField::Notes];
/// Every system actor.
pub(crate) const SYSTEM_ACTORS: [SystemActor; 2] = [SystemActor::Reaper, SystemActor::Admin];

/// Every agent kind.
pub(crate) const AGENT_KINDS: [AgentKind; 5] = [
    AgentKind::Claude,
    AgentKind::Codex,
    AgentKind::Agy,
    AgentKind::Human,
    AgentKind::Other,
];

/// Every macOS memory pressure level.
pub(crate) const MEMORY_LEVELS: [MemoryLevel; 3] = [
    MemoryLevel::Normal,
    MemoryLevel::Warn,
    MemoryLevel::Critical,
];

pub(crate) fn memory_level() -> Object {
    one_of(
        &MEMORY_LEVELS,
        "The macOS kernel's memory pressure level (kern.memorystatus_vm_pressure_level)",
    )
}
pub(crate) fn agent_kind() -> Object {
    one_of(&AGENT_KINDS, "What runs behind an agent id")
}
pub(crate) fn status() -> Object {
    one_of(&STATUSES, "A task's status")
}
pub(crate) fn display_status() -> Object {
    one_of(
        &DISPLAY_STATUSES,
        "The state a supervisor reasons with, worked out from the task",
    )
}
/// The display statuses a project graph may start from: every one but closed.
pub(crate) fn frontier_status() -> Object {
    let open: Vec<DisplayStatus> = DISPLAY_STATUSES
        .into_iter()
        .filter(|status| *status != DisplayStatus::Closed)
        .collect();
    one_of(&open, "An open task's display status")
}
pub(crate) fn phase_state() -> Object {
    one_of(&PhaseState::ALL, "Where a phase stands")
}
pub(crate) fn drift_kind() -> Object {
    one_of(
        &DriftKind::ALL,
        "A way the plan and the work disagree (docs/living-roadmap.md)",
    )
}
pub(crate) fn plan_change_kind() -> Object {
    one_of(
        &PlanChangeKind::ALL,
        "A way a plan has changed since a date (docs/living-roadmap.md)",
    )
}
pub(crate) fn pick_order_or_null() -> Object {
    or_null(one_of(
        &[crate::PickOrder::Roadmap],
        "Pick in this order instead of by priority, then age",
    ))
}
pub(crate) fn plan_reason() -> Object {
    ObjectBuilder::new()
        .schema_type(Type::String)
        .min_length(Some(1))
        .max_length(Some(PlanReason::MAX_CHARS))
        .description(Some(
            "Why the plan changes, 1 to 1000 characters, not only whitespace",
        ))
        .build()
}
pub(crate) fn rank() -> Object {
    ObjectBuilder::new()
        .schema_type(Type::String)
        .pattern(Some("^[0-9a-z]*[1-9a-z]$"))
        .max_length(Some(Rank::MAX_CHARS))
        .description(Some(
            "The task's place among those under the same epic: its siblings come in the order of \
             these. Only an export's line has it",
        ))
        .build()
}
pub(crate) fn kind() -> Object {
    one_of(&KINDS, "What sort of work a task is")
}
pub(crate) fn outcome() -> Object {
    one_of(&OUTCOMES, "How a task was closed")
}
pub(crate) fn blocked_on() -> Object {
    one_of(&BLOCKED_ON, "What a blocked task waits on")
}
pub(crate) fn link_kind() -> Object {
    one_of(&LINK_KINDS, "An edge's kind")
}
pub(crate) fn note_kind() -> Object {
    one_of(&NOTE_KINDS, "What a note records")
}
pub(crate) fn note_source() -> Object {
    ObjectBuilder::new()
        .schema_type(Type::String)
        .min_length(Some(1))
        .max_length(Some(NoteSource::MAX_CHARS))
        .description(Some(
            "What a note was made from: one line of 1 to 300 characters that musterd doesn't \
             interpret, which no other note of the task has",
        ))
        .build()
}
pub(crate) fn note_source_or_null() -> Object {
    or_null(note_source())
}
pub(crate) fn release_note_kind() -> Object {
    ObjectBuilder::from(one_of(
        &NOTE_KINDS,
        "What a release's note records; progress when absent",
    ))
    .default(serde_json::to_value(NoteKind::Progress).ok())
    .build()
}
pub(crate) fn notices() -> ArrayBuilder {
    ArrayBuilder::new()
        .items(one_of(&SUBSCRIBER_KINDS, "What a subscriber is told"))
        .unique_items(true)
        .description(Some(
            "Notices, each at most once: subscriber kinds only, since the holder's follow the claim",
        ))
}
pub(crate) fn notice_kind() -> Object {
    one_of(&NOTICE_KINDS, "What a notice tells")
}
pub(crate) fn notice_number() -> Object {
    ObjectBuilder::new()
        .schema_type(Type::Integer)
        .minimum(Some(0))
        .description(Some(
            "A notice's number, from counter:notices; as a read position, 0 is nothing read",
        ))
        .build()
}
pub(crate) fn push_target() -> RefOr<Schema> {
    let rex = ObjectBuilder::new()
        .schema_type(Type::String)
        .enum_values(Some(["rex"]))
        .description(Some("musterd runs rex-agent tell to the agent itself"));
    let webhook = text(
        "A webhook musterd.toml defines, by its name: 1 to 64 ASCII letters, digits, - and _",
        Some("^webhook:[A-Za-z0-9_-]{1,64}$"),
    );
    OneOfBuilder::new()
        .item(rex)
        .item(webhook)
        .description(Some(
            "A push target: rex, or webhook:<name> for a webhook musterd.toml defines",
        ))
        .into()
}
pub(crate) fn push_target_view() -> Object {
    text(
        "A push target: rex or webhook:<name>; a set of adapters that grows in /v1",
        None,
    )
}
pub(crate) fn inbox_wait() -> Object {
    text(
        "How long to wait for a first notice, humantime text up to 60s, such as 30s",
        None,
    )
}
pub(crate) fn search_fields() -> ArrayBuilder {
    ArrayBuilder::new()
        .items(one_of(&SEARCH_FIELDS, "Where a search hit matched"))
        .unique_items(true)
        .min_items(Some(1))
        .description(Some(
            "The fields in which any word of the query was found: title, body, notes",
        ))
}
pub(crate) fn event_verb() -> Object {
    one_of(&EVENT_VERBS, "What happened")
}
pub(crate) fn system_actor() -> Object {
    one_of(&SYSTEM_ACTORS, "Something musterd does on its own")
}
pub(crate) fn claim_mode() -> Object {
    one_of(
        &[ClaimMode::Fresh, ClaimMode::TakeOverExpired],
        "Whether a claim took an open task or an expired lease",
    )
}
pub(crate) fn claim_end() -> Object {
    one_of(
        &[ClaimEnd::Expired, ClaimEnd::Released],
        "How a claim ended; only an expired one can be revived",
    )
}
pub(crate) fn renew_mode() -> Object {
    one_of(
        &[RenewMode::Extended, RenewMode::Revived],
        "Whether a renewal extended a lease or revived an expired claim",
    )
}
pub(crate) fn repeat() -> Object {
    one_of(
        &[Repeat::New, Repeat::AlreadyYours],
        "Whether a claim was new or the caller's own, returned again",
    )
}
pub(crate) fn task_id() -> Object {
    text(
        "A task id, such as uwb-17",
        Some("^[a-z][a-z0-9-]{0,15}-[1-9][0-9]*$"),
    )
}
pub(crate) fn task_ids() -> ArrayBuilder {
    ArrayBuilder::new()
        .items(task_id())
        .description(Some("Task ids, in id order"))
}
pub(crate) fn skipped_ranks() -> ArrayBuilder {
    ArrayBuilder::new().items(task_id()).description(Some(
        "Tasks whose rank, their place among their siblings, was left out because no task they \
         are under was imported or is here, in id order. The other project's file doesn't bring \
         it back. Absent when there is none",
    ))
}
pub(crate) fn project_key() -> Object {
    text("A project key, such as uwb", Some("^[a-z][a-z0-9-]{0,15}$"))
}
pub(crate) fn watching() -> ArrayBuilder {
    ArrayBuilder::new()
        .items(project_key())
        .unique_items(true)
        .description(Some(
            "The projects named by the agent's live subscriptions that name any notice kind but \
             health, in key order. A server that knows the field always sends it, [] when there \
             are none; absent from an older server",
        ))
}
pub(crate) fn watching_every_project() -> Object {
    ObjectBuilder::new()
        .schema_type(Type::Boolean)
        .description(Some(
            "Whether one of the agent's live subscriptions that name any notice kind but \
             health is for every project; sent, and absent, as watching is",
        ))
        .build()
}
pub(crate) fn machine() -> Object {
    text("A machine, such as mac", Some("^[a-z][a-z0-9-]{0,31}$"))
}
const AGENT_ID: &str = "^[a-z][a-z0-9-]{0,31}:[A-Za-z0-9][A-Za-z0-9._-]{0,47}$";

pub(crate) fn agent_id() -> Object {
    text(
        "An agent, machine:name, such as mac:w-build-3",
        Some(AGENT_ID),
    )
}
pub(crate) fn orchestrator() -> Object {
    text(
        "The agent that orchestrates it, on any machine, as its launcher reported it. Absent \
         when none was reported",
        Some(AGENT_ID),
    )
}
pub(crate) fn created_by() -> Object {
    text(
        "The agent that created the task, or whose report made a procedure step create it. \
         An import keeps the one its file gives. Absent for a task created before the server \
         recorded it",
        Some(AGENT_ID),
    )
}
pub(crate) fn token() -> Object {
    text(
        "A claim token: 64 lowercase hex digits",
        Some("^[0-9a-f]{64}$"),
    )
}
pub(crate) fn event_id() -> Object {
    text("An event's record id", Some("^[a-z0-9]{1,64}$"))
}
pub(crate) fn lease_warn_before() -> Object {
    text(
        "How much lease is left when the holder is warned, humantime text such as 5m",
        None,
    )
}
pub(crate) fn claim_lease() -> Object {
    text(
        "How long the lease the claim last got is, humantime text such as 15m: what the claim, \
         or the renewal that last moved its end, asked for, or the server's default. Absent \
         for a claim made before the server recorded it, until the holder next renews; a \
         renewal that leaves the end where it was then records the time left, rounded up to \
         a whole second",
        None,
    )
}
pub(crate) fn lease() -> Object {
    text("A lease, humantime text from 1s to 24h, such as 15m", None)
}
pub(crate) fn title() -> Object {
    ObjectBuilder::new()
        .schema_type(Type::String)
        .min_length(Some(1))
        .max_length(Some(200))
        .description(Some("A title, 1 to 200 characters"))
        .build()
}
pub(crate) fn project_name() -> Object {
    ObjectBuilder::new()
        .schema_type(Type::String)
        .min_length(Some(1))
        .max_length(Some(ProjectName::MAX_CHARS))
        .description(Some(
            "A project's name, 1 to 100 characters, not only whitespace, with no control characters",
        ))
        .build()
}
pub(crate) fn timestamp() -> Object {
    ObjectBuilder::new()
        .schema_type(Type::String)
        .format(Some(SchemaFormat::KnownFormat(KnownFormat::DateTime)))
        .description(Some("An instant, RFC 3339, from musterd's clock"))
        .build()
}
pub(crate) fn priority() -> Object {
    ObjectBuilder::new()
        .schema_type(Type::Integer)
        .minimum(Some(0))
        .maximum(Some(4))
        .description(Some("Priority, 0 (urgent) to 4"))
        .build()
}
pub(crate) fn count() -> Object {
    ObjectBuilder::new()
        .schema_type(Type::Integer)
        .minimum(Some(0))
        .description(Some("A count"))
        .build()
}

/// `schema`, admitting `null` too: an optional request field, where `null` and absence
/// mean the same, as serde reads both as `None`. An enum's values gain `null` as well,
/// since JSON Schema checks `enum` apart from `type`.
pub(crate) fn or_null(mut schema: Object) -> Object {
    schema.schema_type = match schema.schema_type {
        SchemaType::Type(Type::Null) => SchemaType::Type(Type::Null),
        SchemaType::Type(t) => SchemaType::Array(vec![t, Type::Null]),
        SchemaType::Array(mut types) => {
            if !types.contains(&Type::Null) {
                types.push(Type::Null);
            }
            SchemaType::Array(types)
        }
        SchemaType::AnyValue => SchemaType::AnyValue,
    };
    if let Some(values) = schema.enum_values.as_mut()
        && !values.contains(&Value::Null)
    {
        values.push(Value::Null);
    }
    schema
}

// The nullable schemas of the optional request fields: `schema_with` takes a function's
// path, not a call.
pub(crate) fn lease_or_null() -> Object {
    or_null(lease())
}
pub(crate) fn project_key_or_null() -> Object {
    or_null(project_key())
}
pub(crate) fn token_or_null() -> Object {
    or_null(token())
}
pub(crate) fn timestamp_or_null() -> Object {
    or_null(timestamp())
}
pub(crate) fn task_id_or_null() -> Object {
    or_null(task_id())
}
pub(crate) fn title_or_null() -> Object {
    or_null(title())
}
pub(crate) fn priority_or_null() -> Object {
    or_null(priority())
}

/// Stand-ins for core types in query parameters. A parameter's `schema_with` drops its
/// description and whether it is required, so `IntoParams` is given a type instead, with
/// `inline`, and each of these is a type whose schema is one of the functions above.
macro_rules! param_schemas {
    ($($(#[$doc:meta])* $name:ident => $schema:ident;)*) => {$(
        $(#[$doc])*
        pub(crate) struct $name;

        impl PartialSchema for $name {
            fn schema() -> RefOr<Schema> {
                RefOr::T(Schema::Object($schema()))
            }
        }

        impl ToSchema for $name {}
    )*};
}

param_schemas! {
    /// A project key's schema.
    ProjectKeyParam => project_key;
    /// A task id's schema.
    TaskIdParam => task_id;
    /// An agent's schema.
    AgentIdParam => agent_id;
    /// A status's schema.
    StatusParam => status;
    /// An open display status's schema.
    FrontierParam => frontier_status;
    /// A notice number's schema.
    NoticeNumberParam => notice_number;
    /// An inbox wait's schema.
    InboxWaitParam => inbox_wait;
    /// An instant's schema.
    TimestampParam => timestamp;
}

pub(crate) fn step_kind() -> Object {
    use muster_core::StepKind::{Check, Decision, Record, Task, Work};
    one_of(&[Work, Check, Task, Decision, Record], "The gate's kind")
}

pub(crate) fn reporter() -> Object {
    use muster_core::StepBy::{Anyone, Holder, NotAuthor, Person, TaskHolder};
    or_null(one_of(
        &[Holder, Anyone, NotAuthor, TaskHolder, Person],
        "Who may report this step",
    ))
}

/// Who can't claim a spawned task, in a definition sent: only what this server enforces.
pub(crate) fn exclusion_or_null() -> Object {
    or_null(one_of(
        &[muster_core::SpawnExclusion::Authors],
        "Who can't claim the spawned task",
    ))
}

/// The same in an answer: a name with no `enum`, so a new one reaches an old client.
pub(crate) fn exclusion_view() -> Object {
    text(
        "Who can't claim the spawned task: authors; a set of names that grows in /v1",
        None,
    )
}

pub(crate) fn run_end() -> Object {
    use muster_core::RunEnd::{Abandoned, Breached, Detached, Done};
    or_null(one_of(
        &[Done, Abandoned, Detached, Breached],
        "How the run ended",
    ))
}

/// The evidence fields a definition sent to the server may require: their number and names are
/// `muster_core::ProcedureDef::validate`'s rules. An answer's ([`evidence_rules`]) names no
/// limit, so a later release may raise it.
pub(crate) fn evidence_rules_body() -> Object {
    let name = text("The field's name", Some("^[A-Za-z0-9_-]{1,64}$"));
    ObjectBuilder::from(evidence_rules())
        .max_properties(Some(32))
        .property_names(Some(name))
        .description(Some("Required evidence fields and their types, at most 32"))
        .build()
}
/// The checks a definition sent to the server may name, by `muster_core::ProcedureDef::validate`'s
/// rules. An answer's ([`check_names`]) names no limit, as with [`evidence_rules_body`].
pub(crate) fn check_names_body() -> ArrayBuilder {
    let name = ObjectBuilder::new()
        .schema_type(Type::String)
        .min_length(Some(1))
        .max_length(Some(200))
        .description(Some(
            "A check's name, not blank, with no control characters",
        ));
    check_names()
        .items(name)
        .min_items(Some(1))
        .max_items(Some(32))
        .unique_items(true)
        .description(Some(
            "The outside checks a check step's reporter waits for, by name: 1 to 32, on no other \
             kind of step. The server stores them and doesn't read them",
        ))
}
pub(crate) fn check_names() -> ArrayBuilder {
    ArrayBuilder::new()
        .schema_type(SchemaType::from_iter([Type::Array, Type::Null]))
        .items(text("A check's name", None))
        .description(Some(
            "The outside checks a check step's reporter waits for, by name",
        ))
}
pub(crate) fn evidence_rules() -> Object {
    use muster_core::EvidenceKind::{Int, Sha, Task, Text};
    ObjectBuilder::new()
        .schema_type(Type::Object)
        .additional_properties(Some(utoipa::openapi::schema::AdditionalProperties::RefOr(
            one_of(&[Int, Sha, Text, Task], "Type of the required field").into(),
        )))
        .build()
}
