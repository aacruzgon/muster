//! A line of a Beads `issues.jsonl`, as `POST /v1/import?from=beads` reads it: what the
//! original Beads (`bd export`) writes, older exports included.

use jiff::Timestamp;
use muster_core::Priority;
use serde::de::{DeserializeOwned, Error, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use utoipa::ToSchema;

use crate::schema;

/// The most entries one list of an issue may have: a line of a few megabytes could otherwise
/// hold millions of labels, each many times its size in memory.
const MAX_LIST: usize = 10_000;

/// A list, read no further than [`MAX_LIST`] entries.
fn bounded<'de, D: Deserializer<'de>, T: DeserializeOwned>(from: D) -> Result<Vec<T>, D::Error> {
    struct Bounded<T>(core::marker::PhantomData<T>);

    impl<'de, T: DeserializeOwned> Visitor<'de> for Bounded<T> {
        type Value = Vec<T>;

        fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            write!(f, "a list of at most {MAX_LIST} entries")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut list: A) -> Result<Vec<T>, A::Error> {
            let mut entries = Vec::new();
            while let Some(entry) = list.next_element()? {
                if entries.len() >= MAX_LIST {
                    return Err(A::Error::invalid_length(entries.len() + 1, &self));
                }
                entries.push(entry);
            }
            Ok(entries)
        }
    }

    from.deserialize_seq(Bounded(core::marker::PhantomData))
}

/// One line of a Beads `issues.jsonl`: an issue with its labels, dependencies and comments.
/// Beads owns the format and adds to it, so a field that isn't here is passed over, and a
/// status, type or dependency type is any text. A line whose `_type` is `memory` isn't an
/// issue, and is left out of the import.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
pub struct BeadsIssue {
    /// Its id, such as `bd-a3f8` or `bd-a3f8.1`.
    pub id: String,
    /// The title.
    pub title: String,
    /// The description, which starts the task's body.
    #[serde(default)]
    pub description: Option<String>,
    /// Design notes, a section of the body.
    #[serde(default)]
    pub design: Option<String>,
    /// More notes, a section of the body.
    #[serde(default)]
    pub notes: Option<String>,
    /// Acceptance criteria: a list gives one criterion for each item, any other text is one.
    #[serde(default)]
    pub acceptance_criteria: Option<String>,
    /// The status, such as `open`; `open` when absent.
    #[serde(default)]
    pub status: Option<String>,
    /// The priority, on the same scale as a task's; 2 when absent.
    #[serde(default)]
    #[schema(schema_with = schema::priority, required = false)]
    pub priority: Priority,
    /// The type, such as `task`, `bug` or `epic`; `task` when absent.
    #[serde(default)]
    pub issue_type: Option<String>,
    /// Who was working on it. No claim comes across.
    #[serde(default)]
    pub assignee: Option<String>,
    /// An id in another tracker, such as `gh-9`.
    #[serde(default)]
    pub external_ref: Option<String>,
    /// When it was created. Tasks are numbered in this order.
    #[serde(default)]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub created_at: Option<Timestamp>,
    /// Who created it, as Beads has it. An agent id becomes the task's creator.
    #[serde(default)]
    pub created_by: Option<String>,
    /// When it last changed.
    #[serde(default)]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub updated_at: Option<Timestamp>,
    /// When it should be done.
    #[serde(default)]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub due_at: Option<Timestamp>,
    /// Hidden from ready work until then.
    #[serde(default)]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub defer_until: Option<Timestamp>,
    /// When it was closed.
    #[serde(default)]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub closed_at: Option<Timestamp>,
    /// Why it was closed.
    #[serde(default)]
    pub close_reason: Option<String>,
    /// Its labels.
    #[serde(default, deserialize_with = "bounded")]
    #[schema(max_items = 10_000)]
    pub labels: Vec<String>,
    /// What it depends on.
    #[serde(default, deserialize_with = "bounded")]
    #[schema(max_items = 10_000)]
    pub dependencies: Vec<BeadsDependency>,
    /// Its comments.
    #[serde(default, deserialize_with = "bounded")]
    #[schema(max_items = 10_000)]
    pub comments: Vec<BeadsComment>,
    /// A transient issue (a wisp), which `bd export` leaves out by default, and so does an
    /// import.
    #[serde(default)]
    pub ephemeral: bool,
    /// A template for issues, left out of the import.
    #[serde(default)]
    pub is_template: bool,
}

/// One dependency of a [`BeadsIssue`], which is the end it starts from.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
pub struct BeadsDependency {
    /// The issue it depends on, or for some types an outside name.
    pub depends_on_id: String,
    /// The type, such as `blocks` or `parent-child`.
    #[serde(rename = "type")]
    pub kind: String,
}

/// One comment on a [`BeadsIssue`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
pub struct BeadsComment {
    /// Who wrote it, in Beads' own words.
    pub author: String,
    /// The text.
    pub text: String,
    /// When.
    #[schema(value_type = String, format = DateTime)]
    pub created_at: Timestamp,
}
