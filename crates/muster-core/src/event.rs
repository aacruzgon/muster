//! The append-only history (docs/data-model.md). Commit order comes from the change
//! feed, not from these records (ADR 0004).

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::ids::{AgentId, EventId, TaskId};

/// What happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum EventVerb {
    /// A task was created.
    Created,
    /// Fields other than status changed.
    Edited,
    /// A task was claimed.
    Claimed,
    /// An expired claim was restored to its holder by a renewal (ADR 0003): the
    /// task went back to `in_progress` with the same token and epoch.
    Revived,
    /// A claim was given back.
    Released,
    /// The reaper ended a lease, or a claim took over an expired one.
    Expired,
    /// A task was closed.
    Closed,
    /// A task was blocked.
    Blocked,
    /// A task was unblocked.
    Unblocked,
    /// A closed task was reopened.
    Reopened,
    /// A task was deferred.
    Deferred,
    /// An edge was added.
    Linked,
    /// An edge was removed.
    Unlinked,
    /// A note was added.
    NoteAdded,
}

/// Something `musterd` does on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SystemActor {
    /// The lease reaper.
    Reaper,
    /// `musterd admin`: migrations, restores, `expire-all`.
    Admin,
}

/// Who made a change.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Actor {
    /// An agent, by id.
    Agent(AgentId),
    /// `musterd` itself.
    System(SystemActor),
}

/// One change, as recorded in the `event` table. Named apart from the SSE event of
/// `/v1/stream` (rule 12). `before` and `after` never carry a claim token: a claim
/// appears as its agent, epoch and lease end only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// The event's record id.
    pub id: EventId,
    /// The task it concerns, if any.
    pub task: Option<TaskId>,
    /// Who made it.
    pub actor: Actor,
    /// What happened.
    pub verb: EventVerb,
    /// The changed fields before, as JSON.
    pub before: Option<serde_json::Value>,
    /// The changed fields after, as JSON.
    pub after: Option<serde_json::Value>,
    /// `musterd`'s time of the change.
    pub at: Timestamp,
}
