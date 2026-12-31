//! What a lookup of similar tasks reads of each (docs/duplicate-tasks.md, "How it is
//! computed"): a task without its large fields, and the task a closed duplicate leads to.

use std::collections::{BTreeMap, BTreeSet};

use muster_core::{Outcome, Status, Task, TaskId, Title, is_audit, is_closed_duplicate};

use crate::{Store, StoreResult};

/// A task without its large fields: what says whether it is similar to another, and what
/// naming it shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskHead {
    /// Its id.
    pub id: TaskId,
    /// Its title.
    pub title: Title,
    /// Its labels.
    pub labels: BTreeSet<String>,
    /// Its status.
    pub status: Status,
    /// How it was closed, if it is.
    pub outcome: Option<Outcome>,
    /// Whether a run spawned it, as an audit is.
    pub serves: bool,
}

impl TaskHead {
    /// `task`'s.
    pub fn of(task: &Task) -> Self {
        Self {
            id: task.id.clone(),
            title: task.title.clone(),
            labels: task.labels.clone(),
            status: task.status(),
            outcome: task.state().closure().map(|c| c.outcome),
            serves: task.serves.is_some(),
        }
    }

    /// Whether the task is an audit ([`is_audit`]).
    pub fn is_audit(&self) -> bool {
        is_audit(&self.labels, self.serves)
    }

    /// Whether the task was closed as a duplicate ([`is_closed_duplicate`]).
    pub fn is_closed_duplicate(&self) -> bool {
        is_closed_duplicate(self.status, self.outcome)
    }
}

/// One closed duplicate's walk along its `duplicates` edges.
struct Walk {
    from: TaskId,
    /// Every task it has reached, so that a loop ends.
    seen: BTreeSet<TaskId>,
    /// The tasks its last hop reached first.
    frontier: BTreeSet<TaskId>,
}

/// The task to name for each of `duplicates`, tasks closed as a duplicate: the nearest one its
/// `duplicates` edges lead to that isn't itself closed as a duplicate, and of several as near the
/// one with the lowest id. A duplicate whose edges lead only to closed duplicates, which may
/// form a loop, or nowhere, has none.
///
/// It visits a task once for each duplicate, so it ends whatever the edges, and reads each hop of
/// them all together ([`Store::duplicate_targets`]).
///
/// # Errors
/// When a read fails.
pub async fn survivors<S: Store>(
    store: &S,
    duplicates: &[TaskId],
) -> StoreResult<BTreeMap<TaskId, TaskHead>> {
    let mut walks: Vec<Walk> = duplicates
        .iter()
        .map(|id| Walk {
            from: id.clone(),
            seen: [id.clone()].into(),
            frontier: [id.clone()].into(),
        })
        .collect();
    let mut targets: BTreeMap<TaskId, Vec<TaskHead>> = BTreeMap::new();
    let mut found = BTreeMap::new();
    while !walks.is_empty() {
        let unread: BTreeSet<TaskId> = walks
            .iter()
            .flat_map(|walk| &walk.frontier)
            .filter(|id| !targets.contains_key(*id))
            .cloned()
            .collect();
        if !unread.is_empty() {
            let unread: Vec<TaskId> = unread.into_iter().collect();
            let read = store.duplicate_targets(&unread).await?;
            targets.extend(unread.into_iter().map(|id| (id, Vec::new())));
            for (from, to) in read {
                targets.entry(from).or_default().push(to);
            }
        }
        walks.retain_mut(|walk| {
            let reached: Vec<&TaskHead> = walk
                .frontier
                .iter()
                .filter_map(|id| targets.get(id))
                .flatten()
                .collect();
            let alive = reached
                .iter()
                .filter(|to| !to.is_closed_duplicate())
                .min_by(|a, b| a.id.cmp(&b.id));
            if let Some(&alive) = alive {
                found.insert(walk.from.clone(), alive.clone());
                return false;
            }
            walk.frontier = reached
                .into_iter()
                .filter(|to| walk.seen.insert(to.id.clone()))
                .map(|to| to.id.clone())
                .collect();
            !walk.frontier.is_empty()
        });
    }
    Ok(found)
}
