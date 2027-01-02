//! A project's roadmap as the store reads and changes it. The rules are `muster-core`'s
//! ([`muster_core::roadmap`], [`muster_core::place_of`], [`muster_core::decide_roadmap`]): what
//! is here reads the facts they need, which [`muster_core::PlanFacts`] lists, and writes what a
//! change decides.
//!
//! - [`view`]: the facts of a whole plan, bounded, what has happened since a date, and the facts
//!   of one task's place.
//! - [`change`]: the facts of a request, and its one commit.
//! - [`rows`]: how both read a task and its links.

mod change;
mod rows;
mod view;

use muster_core::{PlanTime, PlanView, ProjectKey, RoadmapDecision, RoadmapRequest};

use crate::{NotImplemented, PendingTask, StoreError, StoreResult};

pub(crate) use change::change_roadmap;
pub(crate) use view::{place, roadmap};

/// What a roadmap is read for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoadmapQuery {
    /// The project.
    pub project: ProjectKey,
    /// The whole plan, a part of it, or only its counts.
    pub view: PlanView,
    /// The plan as it is, as it was on a date, or with what has changed since one.
    pub time: PlanTime,
}

/// A request to change a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoadmapWrite {
    /// The project.
    pub project: ProjectKey,
    /// The changes and their reason.
    pub request: RoadmapRequest,
    /// Whether to say what would change and write nothing.
    pub dry_run: bool,
    /// The caller's launcher, if it named one: a worker's request is refused.
    pub launcher: Option<String>,
}

/// What a change to a plan did, or would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoadmapChanged {
    /// The request.
    pub write: RoadmapWrite,
    /// What it wrote.
    pub decision: RoadmapDecision,
}

/// What a store that doesn't serve roadmaps answers.
pub(crate) fn pending<T>(operation: &'static str) -> core::future::Ready<StoreResult<T>> {
    core::future::ready(Err(StoreError::Unavailable(Box::new(NotImplemented {
        task: PendingTask::Roadmap,
        operation,
    }))))
}
