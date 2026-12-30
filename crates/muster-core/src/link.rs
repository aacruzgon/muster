//! Edges between tasks (docs/data-model.md).

use core::fmt;

use serde::{Deserialize, Serialize};

use crate::ids::TaskId;

/// The most tasks (root included) one dependency graph walk keeps before truncating.
pub const GRAPH_MAX_TASKS: usize = 512;

/// The most links one dependency graph walk keeps before truncating.
pub const GRAPH_MAX_LINKS: usize = 2048;

/// The most tasks one project's graph holds; its open tasks come first.
pub const PROJECT_GRAPH_MAX_TASKS: usize = 2048;

/// The most links one project's graph holds; those between open tasks come first.
pub const PROJECT_GRAPH_MAX_LINKS: usize = 8192;

/// The most `blocks` hops from its frontier that a project's graph may be asked for.
pub const PROJECT_GRAPH_MAX_HOPS: u8 = 6;

/// The kinds of edge between two tasks. The wire spelling is the edge table's name
/// (`parent_of`), one spelling everywhere (rule 16).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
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

impl fmt::Display for LinkKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Blocks => "blocks",
            Self::ParentOf => "parent_of",
            Self::RelatesTo => "relates_to",
            Self::Duplicates => "duplicates",
        })
    }
}

impl LinkKind {
    /// Whether edges of this kind must form a directed acyclic graph, so `musterd`
    /// refuses a link that would close a cycle.
    pub const fn is_acyclic(self) -> bool {
        matches!(self, Self::Blocks | Self::ParentOf)
    }
}

/// A link that can't exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum LinkError {
    /// Both ends are the same task.
    #[error("a task can't link to itself")]
    ToItself,
}

/// An edge from one task to another; never from a task to itself.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "RawLink")]
pub struct Link {
    kind: LinkKind,
    from: TaskId,
    to: TaskId,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLink {
    kind: LinkKind,
    from: TaskId,
    to: TaskId,
}

impl TryFrom<RawLink> for Link {
    type Error = LinkError;
    fn try_from(r: RawLink) -> Result<Self, LinkError> {
        Self::new(r.kind, r.from, r.to)
    }
}

impl Link {
    /// An edge of `kind` from `from` to `to`.
    ///
    /// # Errors
    /// When `from` and `to` are the same task.
    pub fn new(kind: LinkKind, from: TaskId, to: TaskId) -> Result<Self, LinkError> {
        if from == to {
            return Err(LinkError::ToItself);
        }
        Ok(Self { kind, from, to })
    }

    /// What the edge means.
    pub const fn kind(&self) -> LinkKind {
        self.kind
    }

    /// Where it starts.
    pub const fn from(&self) -> &TaskId {
        &self.from
    }

    /// Where it ends.
    pub const fn to(&self) -> &TaskId {
        &self.to
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_cant_link_to_itself_in_rust_or_in_json() {
        let a: TaskId = "uwb-1".parse().unwrap();
        assert_eq!(
            Link::new(LinkKind::Blocks, a.clone(), a),
            Err(LinkError::ToItself)
        );
        let err = serde_json::from_str::<Link>(r#"{"kind":"blocks","from":"uwb-1","to":"uwb-1"}"#)
            .unwrap_err();
        assert!(err.to_string().contains("itself"), "{err}");
        let ok: Link =
            serde_json::from_str(r#"{"kind":"parent_of","from":"uwb-1","to":"uwb-2"}"#).unwrap();
        assert_eq!(ok.kind(), LinkKind::ParentOf);
    }

    #[test]
    fn a_kind_shows_its_wire_name_and_only_blocks_and_parent_of_are_acyclic() {
        for (kind, name, acyclic) in [
            (LinkKind::Blocks, "blocks", true),
            (LinkKind::ParentOf, "parent_of", true),
            (LinkKind::RelatesTo, "relates_to", false),
            (LinkKind::Duplicates, "duplicates", false),
        ] {
            assert_eq!(kind.to_string(), name);
            assert_eq!(serde_json::to_value(kind).unwrap(), name);
            assert_eq!(kind.is_acyclic(), acyclic, "{name}");
        }
    }
}
