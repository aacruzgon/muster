//! The two rules of a roadmap that the schema can't express (docs/living-roadmap.md, "Contract
//! and schema"): a project's root is one of its own epics, under nothing, and a task with a rank
//! is under something, since a rank is a place there.

use super::{Finding, VerifyError, failing};
use crate::admin::sql::Sql;

/// The tables the check reads. It is skipped when one is missing, which is a finding itself.
pub(super) const TABLES: [&str; 3] = ["project", "task", "parent_of"];

/// Holds for a project whose root isn't one of its epics, or is under another. One that isn't a
/// task's record at all is the field check's.
const BAD_ROOT: &str = "type::is_record(roadmap) AND record::tb(roadmap) = 'task' \
    AND !(record::exists(roadmap) AND roadmap.kind = 'epic' AND roadmap.project = id \
    AND count(roadmap<-parent_of) = 0)";
const LOOSE_RANK: &str = "rank != NONE AND count(<-parent_of) = 0";

/// How a roadmap breaks a rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RoadmapGap {
    /// A root that isn't an epic of its project, or is under something.
    Root,
    /// A task under nothing that has a rank.
    Rank,
}

impl RoadmapGap {
    /// What is wrong, as a finding says it.
    pub(super) const fn describe(self) -> &'static str {
        match self {
            Self::Root => {
                "project: a roadmap whose root isn't one of the project's epics, or is under \
                 another task"
            }
            Self::Rank => "task: a rank with no parent to have it under",
        }
    }
}

pub(super) async fn check(sql: &Sql) -> Result<Vec<Finding>, VerifyError> {
    let mut findings = Vec::new();
    for (gap, table, condition) in [
        (RoadmapGap::Root, "project", BAD_ROOT),
        (RoadmapGap::Rank, "task", LOOSE_RANK),
    ] {
        let failing = failing(sql, table, condition).await?;
        findings.extend(failing.map(|failing| Finding::Roadmap { gap, failing }));
    }
    Ok(findings)
}
