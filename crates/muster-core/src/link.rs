//! Edges between tasks (docs/data-model.md).

use serde::{Deserialize, Serialize};

use crate::ids::TaskId;

/// The kinds of edge between two tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LinkKind {
    /// `from` must close before `to` is ready.
    Blocks,
    /// `from` is the epic, `to` a subtask. A task has at most one parent.
    ParentOf,
    /// Informational.
    RelatesTo,
    /// `from` duplicates `to`.
    Duplicates,
}

impl LinkKind {
    /// Whether edges of this kind must form a directed acyclic graph, so `musterd`
    /// refuses a link that would close a cycle.
    pub const fn is_acyclic(self) -> bool {
        matches!(self, Self::Blocks | Self::ParentOf)
    }
}

/// An edge from one task to another.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Link {
    /// What the edge means.
    pub kind: LinkKind,
    /// Where it starts.
    pub from: TaskId,
    /// Where it ends.
    pub to: TaskId,
}
