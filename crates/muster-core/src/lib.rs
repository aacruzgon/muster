#![doc = include_str!("../README.md")]

mod agent;
mod error;
mod event;
mod ids;
mod lease;
mod lifecycle;
mod link;
mod note;
mod project;
mod readiness;
mod subscription;
mod task;

pub use agent::{Agent, AgentKind};
pub use error::{ExitCode, UnknownExitCode};
pub use event::{Actor, Event, EventVerb, SystemActor};
pub use ids::{
    AgentId, ClaimEpoch, ClaimToken, IdError, IdempotencyKey, Machine, ProjectKey, TaskId,
    TaskNumber,
};
pub use lease::{
    ClaimDecision, Credential, HolderAction, HolderDecision, HolderRefusal, Holding, LeaseLost,
    LeasePolicy, RenewDecision, check_holder, decide_claim, decide_holder_action, decide_renewal,
};
pub use lifecycle::{Action, ClaimMode, RuleViolation, transition};
pub use link::{Link, LinkError, LinkKind};
pub use note::{Note, NoteKind};
pub use project::{Project, RepoMatch};
pub use readiness::{NotReady, Readiness, ReadinessFacts, assess};
pub use subscription::Subscription;
pub use task::{
    Blocked, BlockedOn, Claim, ClaimEnd, Closure, InvariantViolation, LastClaim, Outcome, Priority,
    PriorityOutOfRange, Revision, Status, Task, TaskKind, TaskParts, TaskState, Title, TitleError,
};
