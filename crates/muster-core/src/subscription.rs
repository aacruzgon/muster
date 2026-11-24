//! Who is told about which changes (docs/rex-agent-integration.md, "Notifications").

use std::collections::BTreeSet;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::event::EventVerb;
use crate::ids::{AgentId, ProjectKey};

/// A subscription to task changes, delivered through `rex-agent tell`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscription {
    /// The `rex-agent` address to tell, such as `mac:alancruz-ad`.
    pub address: AgentId,
    /// The project, or every project.
    pub project: Option<ProjectKey>,
    /// The changes wanted.
    pub verbs: BTreeSet<EventVerb>,
    /// When it lapses, if ever.
    pub expires_at: Option<Timestamp>,
}
