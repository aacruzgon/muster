//! Projects (docs/data-model.md).

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::ids::{Machine, ProjectKey, TaskNumber};

/// How a repository is recognised as belonging to a project. The mapping is held
/// by the server, so both machines share it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "by")]
#[non_exhaustive]
pub enum RepoMatch {
    /// The repository's `origin` remote URL, the same on every machine.
    Remote {
        /// The URL.
        url: String,
    },
    /// A checkout's absolute path on one machine.
    Path {
        /// The machine the path is on.
        machine: Machine,
        /// The path.
        path: String,
    },
}

/// A project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    /// The key and task-id prefix.
    pub key: ProjectKey,
    /// A readable name.
    pub name: String,
    /// The repositories that map to it.
    pub repos: Vec<RepoMatch>,
    /// The number the next task will get (`next_number` in the schema too).
    pub next_number: TaskNumber,
    /// When it was created.
    pub created_at: Timestamp,
}
