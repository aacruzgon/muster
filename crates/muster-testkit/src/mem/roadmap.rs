//! A project's roadmap in memory: the facts `muster-core` works it out from, and the writes it
//! decides.

use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use muster_core::{
    ClaimEpoch, Credential, DEFAULT_GATE, DisplayStatus, EventVerb, Link, LinkKind, NewRoot,
    NoteKind, Outcome, Place, Placed, PlanFacts, PlanReason, PlanTask, Priority, ProjectKey,
    Revision, RoadmapDecision, Status, Task, TaskId, TaskKind, TaskParts, TaskState,
};
use muster_store::{
    CloseRequest, Missing, RoadmapChanged, RoadmapWrite, StoreError, StoreResult, WriteContext,
};
use serde_json::json;

use super::{HolderOp, Internal, State, Tx, add_note, holder_action};

impl State {
    /// Whether `id` is the root of a project's roadmap.
    pub(super) fn is_root(&self, id: &TaskId) -> bool {
        self.projects
            .values()
            .any(|p| p.roadmap.as_ref() == Some(id))
    }

    /// The project's plan at `now`. Nothing here is too large to give whole, so it has every
    /// task of every project.
    pub(super) fn plan_facts(
        &self,
        project: &ProjectKey,
        now: Timestamp,
    ) -> StoreResult<PlanFacts> {
        self.known(Some(project))?;
        let parents: BTreeMap<&TaskId, &TaskId> = self
            .links
            .iter()
            .filter(|l| l.kind() == LinkKind::ParentOf)
            .map(|l| (l.to(), l.from()))
            .collect();
        let tasks = self.tasks.keys().map(|id| {
            let task = self.read_task(id)?;
            let blockers = self.blocker_statuses(id);
            let blocked_on = task.state().blocked().map(|b| b.on);
            let display = DisplayStatus::of(&self.facts(task, &blockers, now), blocked_on);
            let parent = parents.get(id).copied().cloned();
            Ok(PlanTask::of(task, parent, display))
        });
        let roots = self.projects.values().filter(|p| p.key != *project);
        let links = self.links.iter().filter(|l| l.kind() != LinkKind::ParentOf);
        Ok(PlanFacts {
            project: project.clone(),
            root: self.projects.get(project).and_then(|p| p.roadmap.clone()),
            other_roots: roots.filter_map(|p| p.roadmap.clone()).collect(),
            tasks: tasks.collect::<StoreResult<_>>()?,
            links: links.cloned().collect(),
            cut: BTreeSet::new(),
            truncated: false,
        })
    }

    /// Where a task is in its own project's roadmap. The place doesn't depend on the time.
    pub(super) fn place_of(&self, id: &TaskId) -> StoreResult<Option<Place>> {
        let has_one = self.projects.get(&id.project);
        if has_one.is_none_or(|p| p.roadmap.is_none()) {
            return Ok(None);
        }
        let facts = self.plan_facts(&id.project, Timestamp::UNIX_EPOCH)?;
        Ok(muster_core::place_of(&facts, id))
    }

    pub(super) fn decide_roadmap(
        &self,
        write: &RoadmapWrite,
        now: Timestamp,
    ) -> StoreResult<RoadmapDecision> {
        let facts = self.plan_facts(&write.project, now)?;
        let project = self
            .projects
            .get(&write.project)
            .ok_or_else(|| StoreError::NotFound(Missing::Project(write.project.clone())))?;
        let next = TaskId {
            project: project.key.clone(),
            number: project.next_number,
        };
        let launcher = write.launcher.as_deref();
        let decision = muster_core::decide_roadmap(&facts, &next, &write.request, launcher, now);
        Ok(decision?)
    }
}

impl Tx<'_> {
    pub(super) fn change_roadmap(
        &mut self,
        ctx: &WriteContext,
        write: &RoadmapWrite,
    ) -> StoreResult<RoadmapChanged> {
        let decision = self.st.decide_roadmap(write, self.now)?;
        let reason = &write.request.reason;
        if let Some(root) = &decision.root {
            self.name_root(ctx, &write.project, root, reason)?;
        }
        for placed in &decision.placed {
            self.place(placed, reason)?;
        }
        for id in &decision.gated {
            let gate = vec![DEFAULT_GATE.to_owned()];
            let after = json!({"acceptance": gate});
            self.modify(id, |p| p.acceptance = gate)?;
            let before = json!({"acceptance": []});
            self.event(id, EventVerb::Edited, Some(before), Some(after))?;
        }
        for link in &decision.links {
            self.add_link(link.clone())?;
        }
        for id in &decision.closed {
            let close = CloseRequest {
                task: id.clone(),
                credential: Credential::NoToken,
                outcome: Outcome::Superseded,
                duplicate_of: None,
                report: Some(reason.to_string()),
            };
            holder_action(self, id, &HolderOp::Close(&close), &close.credential)?;
            add_note(self, id, NoteKind::Report, reason.to_string())?;
        }
        Ok(RoadmapChanged {
            write: write.clone(),
            decision,
        })
    }

    fn name_root(
        &mut self,
        ctx: &WriteContext,
        project: &ProjectKey,
        root: &NewRoot,
        reason: &PlanReason,
    ) -> StoreResult<()> {
        let id = &root.epic.id;
        let of = self
            .st
            .projects
            .get_mut(project)
            .ok_or_else(|| StoreError::NotFound(Missing::Project(project.clone())))?;
        of.roadmap = Some(id.clone());
        if root.created {
            let next = of.next_number.next();
            of.next_number = next.ok_or(Internal::Exhausted("task numbers"))?;
            self.insert_new(new_epic(ctx, root, self.now)?);
            let snapshot = json!({
                "status": Status::Open,
                "title": root.epic.title,
                "kind": TaskKind::Epic,
                "priority": Priority::DEFAULT,
                "labels": [],
            });
            self.event(id, EventVerb::Created, None, Some(snapshot))?;
        }
        let (before, after) = root.event(reason);
        self.event(id, EventVerb::Placed, Some(before), Some(after))
    }

    fn place(&mut self, placed: &Placed, reason: &PlanReason) -> StoreResult<()> {
        let id = &placed.task;
        if placed.before.parent != placed.after.parent {
            let is_parent = |l: &Link| l.kind() == LinkKind::ParentOf && l.to() == id;
            self.st.links.retain(|l| !is_parent(l));
            if let Some(parent) = &placed.after.parent {
                let link = Link::new(LinkKind::ParentOf, parent.clone(), id.clone())?;
                self.st.links.push(link);
            }
        }
        // Both, so that another move under either conflicts with this one.
        let parents = [&placed.before.parent, &placed.after.parent];
        for parent in parents.into_iter().flatten() {
            self.touch(parent)?;
        }
        self.modify(id, |p| p.rank.clone_from(&placed.after.rank))?;
        let (before, after) = placed.event(reason, |id| self.rev_of(id).map(Revision::get))?;
        self.event(id, EventVerb::Placed, Some(before), Some(after))
    }
}

/// The root a request creates: an epic with a title and nothing else.
fn new_epic(ctx: &WriteContext, root: &NewRoot, now: Timestamp) -> StoreResult<Task> {
    Ok(Task::new(TaskParts {
        procedure: None,
        serves: None,
        decisions: Vec::new(),
        id: root.epic.id.clone(),
        title: root.epic.title.clone(),
        body: String::new(),
        kind: TaskKind::Epic,
        priority: Priority::DEFAULT,
        state: TaskState::Open,
        labels: BTreeSet::new(),
        acceptance: Vec::new(),
        files: Vec::new(),
        last_claim: None,
        claim_epoch: ClaimEpoch::NEVER,
        defer_until: None,
        rank: None,
        rev: Revision::FIRST,
        created_by: Some(ctx.agent.clone()),
        created_at: now,
        updated_at: now,
    })?)
}
