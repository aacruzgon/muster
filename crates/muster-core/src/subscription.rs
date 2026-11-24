//! Who is told about which changes (docs/rex-agent-integration.md, "Notifications").

use std::collections::BTreeSet;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::ids::{AgentId, ProjectKey};

/// What a subscriber can be told. Readiness is computed, not an event, so "became
/// ready" is a notice of its own, found by the notifier (ADR 0004).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum NoticeKind {
    /// A task became ready: its last blocker closed, a deferral ended, or it was
    /// unblocked, reopened or created ready.
    Ready,
    /// A task was blocked.
    Blocked,
    /// A task was closed.
    Closed,
    /// A lease expired.
    Expired,
}

impl NoticeKind {
    /// What `muster watch` subscribes to when no `--notice` is given.
    pub const DEFAULT: [Self; 4] = [Self::Ready, Self::Blocked, Self::Closed, Self::Expired];
}

/// A subscription to task changes, delivered through `rex-agent tell`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscription {
    /// The `rex-agent` address to tell, such as `mac:alancruz-ad`.
    pub address: AgentId,
    /// The project, or every project.
    pub project: Option<ProjectKey>,
    /// The notices wanted.
    pub notices: BTreeSet<NoticeKind>,
    /// When it lapses; never, when absent.
    pub expires_at: Option<Timestamp>,
}
