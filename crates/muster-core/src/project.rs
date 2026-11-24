//! Projects (docs/data-model.md).

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::ids::{ProjectKey, TaskNumber};

/// How a repository is recognised as belonging to a project. The mapping is held
/// by the server, so both machines share it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "by", content = "value")]
#[non_exhaustive]
pub enum RepoMatch {
    /// The repository's `origin` remote URL.
    Remote(String),
    /// An absolute path on one machine.
    Path(String),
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
    /// The number the next task will get.
    pub next_number: TaskNumber,
    /// When it was created.
    pub created_at: Timestamp,
}
