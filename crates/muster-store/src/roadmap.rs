//! A project's roadmap as the store reads and changes it. The rules are `muster-core`'s
//! ([`muster_core::roadmap`], [`muster_core::decide_roadmap`]).

use muster_core::{PlanView, ProjectKey, RoadmapDecision, RoadmapRequest};

use crate::{NotImplemented, PendingTask, StoreError, StoreResult};

/// What a roadmap is read for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoadmapQuery {
    /// The project.
    pub project: ProjectKey,
    /// The whole plan, a part of it, or only its counts.
    pub view: PlanView,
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
