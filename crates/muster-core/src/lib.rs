#![doc = include_str!("../README.md")]

mod agent;
mod brief;
mod display;
pub mod doctor;
mod error;
mod event;
mod feed;
mod ids;
mod lease;
mod lifecycle;
mod link;
mod machine;
mod note;
mod notice;
mod notify;
mod procedure;
mod project;
mod readiness;
mod remote;
mod responder;
mod roadmap;
mod run_notice;
mod search;
mod similar;
mod subscription;
mod task;
mod task_text;

pub use agent::{Agent, AgentKind, is_person};
pub use brief::{Brief, BriefNeighbour, BriefNote, BriefPlace};
pub use display::DisplayStatus;
pub use error::{ExitCode, UnknownExitCode};
pub use event::{
    Actor, BadCursor, EventTask, EventVerb, HistoryEntry, HistoryPosition, SystemActor,
};
pub use feed::{ClockCheck, Versionstamp, check_clock};
pub use ids::{
    AgentId, ClaimEpoch, ClaimToken, EventId, IdError, IdempotencyKey, Machine, ProjectKey, TaskId,
    TaskNumber,
};
pub use lease::{
    ClaimDecision, Credential, EditGuard, EditRefusal, ExpiryDecision, HolderAction,
    HolderDecision, HolderRefusal, Holding, Lease, LeaseError, LeaseLost, LeasePolicy,
    RenewDecision, RenewMode, Repeat, check_holder, decide_claim, decide_edit, decide_expire_all,
    decide_expiry, decide_holder_action, decide_renewal, expiry_for_round, granted_lease,
    is_stale_claim,
};
pub use lifecycle::{Action, ClaimMode, RuleViolation, transition};
pub use link::{
    GRAPH_MAX_LINKS, GRAPH_MAX_TASKS, Link, LinkError, LinkKind, PROJECT_GRAPH_MAX_HOPS,
    PROJECT_GRAPH_MAX_LINKS, PROJECT_GRAPH_MAX_TASKS,
};
pub use machine::{
    GpuReading, MachineReading, MachineReadingError, MachineSample, MachineState, MemoryLevel,
    Strain, assess_machine,
};
pub use note::{
    Note, NoteKind, NoteSource, NoteSourceError, quoted, readable, withheld_text, written_out,
};
pub use notice::{
    HealthChange, HealthLevel, HolderOnly, INBOX_PAGE, InboxWait, InboxWaitError, NewNotice,
    Notice, NoticeDetail, NoticeKind, NoticeNumber, NoticeShape, PushTarget, PushTargetError,
    WebhookName, short_line,
};
pub use notify::{
    EventFacts, PushBatch, deferral_source, event_notices, event_source, lease_expiring,
    lease_source, lease_warning_due, ready_notices, revision_source, snapshot_blocked_on,
    snapshot_holder, snapshot_note_kind, subscribers, summary,
};
pub use procedure::*;
pub use project::{Project, ProjectName, ProjectNameError, RepoMatch};
pub use readiness::{NotReady, Readiness, ReadinessFacts, SpawnRound, assess};
pub use remote::{RemoteError, RepoRemote};
pub use responder::{
    REPORTER, SEEN_WITHIN, VIEWER, Watcher, first_responder, is_live, is_person_or_view,
};
pub use roadmap::{
    Adopt, CurrentPhase, DEFAULT_GATE, Destination, Drift, DriftKind, NEXT_SHOWN, NamedTask,
    Neighbour, NewRoot, ParentChange, PhaseState, Place, Placed, PlanChange, PlanChangeKind,
    PlanEvent, PlanFacts, PlanHistory, PlanReason, PlanRun, PlanTask, PlanTime, PlanView, Position,
    Progress, ROADMAP_MAX_CHANGES, ROADMAP_MAX_LINKS, ROADMAP_MAX_WRITES, Rank, RankError,
    ReasonError, Roadmap, RoadmapChange, RoadmapDecision, RoadmapError, RoadmapNode,
    RoadmapRequest, RootEpic, STALE_AFTER, Spot, dated_roadmap, decide_roadmap, place_of,
    plan_order, roadmap,
};
pub use run_notice::{
    Back, Past, RunFacts, RunLabel, RunMove, decision_notices, is_imported, run_notices,
};
pub use search::{
    INDEXED_CHARS, MAX_SEARCH_BYTES, MAX_SEARCH_WORDS, STOPWORDS, SearchField, SearchText,
    SearchTextError, indexed_part, is_stopword,
};
pub use similar::{
    AUDIT_LABEL, SIMILAR_CANDIDATES, SIMILAR_NAMED, SIMILAR_SCORE, SIMILAR_TERMS, WeighedTitle,
    is_audit, is_closed_duplicate, similar_titles, similarity,
};
pub use subscription::Subscription;
pub use task::{
    Blocked, BlockedOn, Claim, ClaimEnd, Closure, InvariantViolation, LastClaim, Outcome, Priority,
    PriorityOutOfRange, Revision, Status, Task, TaskKind, TaskParts, TaskRecord, TaskState, Title,
    TitleError,
};
pub use task_text::{NOTES_BYTES, TaskText};
