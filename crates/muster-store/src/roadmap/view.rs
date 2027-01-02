//! The facts a plan is shown from ([`muster_core::roadmap`], [`muster_core::place_of`]).
//!
//! **What is read** is what [`muster_core::PlanFacts`] lists, in this order, so that what there is
//! no room or time for is the least of it:
//!
//! 1. the project's open tasks, judged as its graph judges them, the ones being worked on first;
//! 2. the tree under the root, a level at a time, closed tasks included;
//! 3. for the open tasks that the tree hasn't, what each is under, and what is under the epics;
//! 4. the tasks that runs made for any of those;
//! 5. the links that drift is judged by, with the tasks they lead to, and the phases' gates.
//!
//! **It is bounded** as the project's graph is: at most [`PROJECT_GRAPH_MAX_TASKS`] open tasks,
//! [`MOST_TASKS`] in all, and half of the call's time for reading more. An epic some of whose
//! tasks were left out is among [`PlanFacts::cut`], so its counts say that they aren't whole.
//!
//! A plan on a date, and what changed since one, is worked out from the same and from what
//! [`history`] reads after it, in another quarter of the call's time.

mod history;

use std::collections::{BTreeMap, BTreeSet};

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    Link, LinkKind, PROJECT_GRAPH_MAX_TASKS, Place, PlanFacts, PlanTask, PlanView, ProjectKey,
    Roadmap, Status, TaskId, TaskKind,
};
use serde::Deserialize;
use surrealdb::types::{Array, RecordId, SurrealValue, Value};
use tokio::time::Instant;

use super::RoadmapQuery;
use super::rows::{self, Edges, Roots, all_edges, by_task, some_edges};
use crate::read::{decode, judge, judged, page_of, project_record, records, task_record};
use crate::surreal::{Fail, Param, Stmt, SurrealStore, Tx};
use crate::{StoreError, StoreResult};

const PROJECT: Param = Param::new("project");
const STATUS: Param = Param::new("status");
const IDS: Param = Param::new("ids");
const PAGE: Param = Param::new("page");
const FIRST: Param = Param::new("first");
const LAST: Param = Param::new("last");

/// The most tasks a plan is read from, closed ones included: more than a project of N4's has.
const MOST_TASKS: usize = 16_384;

/// The most links of one kind and way that one part of the plan's tasks gives.
const MOST_LINKS: usize = 16_384;

/// How many tasks deep a plan is followed up or down. Nothing real is near it.
const LEVELS: usize = 64;

/// How many tasks of another project are looked for the tasks that serve them at once.
const SERVED_AT_ONCE: usize = 256;

/// The most text that the phases' gates come to, in bytes.
const GATES: usize = 4 << 20;

/// The project's tasks of one status, as its graph reads them, with how many of its questions a
/// person hasn't answered.
macro_rules! open_tasks {
    ($from:expr) => {
        judged!(
            "count((decisions ?? [])[WHERE answer = NONE AND to = 'person']) AS asks, ",
            $from
        )
    };
}
const OPEN_IN_PROJECT: &str = open_tasks!(
    "task WHERE project = $project AND status = $status \
     ORDER BY priority, created_at, id LIMIT $page"
);
const OPEN_BY_ID: &str = open_tasks!("$ids");

/// Every task of a project that a run made, with the one it serves, which is the project's too:
/// a range of `task_serves`. That costs less than asking for those of each task of a plan.
const SERVING_IN_PROJECT: &str = "SELECT record::id(id) AS from_key, \
    record::id(serves.task) AS to_key FROM task \
    WHERE serves.task > $first AND serves.task < $last LIMIT $page";
const SERVING: &str = "SELECT record::id(id) AS from_key, record::id(serves.task) AS to_key \
    FROM task WHERE serves.task IN $ids LIMIT $page";

/// How long each task's criteria are together, and the criteria.
const GATE_SIZES: &str = "SELECT record::id(id) AS key, \
    string::len(array::join(acceptance, '')) AS size FROM $ids";
const GATE_TEXTS: &str = "SELECT record::id(id) AS key, acceptance FROM $ids";

const ROOT: &str = "SELECT VALUE roadmap FROM ONLY $project";

/// [`crate::Store::roadmap`]: every read in one transaction, so in one snapshot.
pub(crate) async fn roadmap(
    store: &SurrealStore,
    query: &RoadmapQuery,
    now: Timestamp,
) -> StoreResult<Roadmap> {
    read(store, query, now, history::CLOCKS).await
}

/// [`roadmap`], for clocks that are at most `clocks` apart.
async fn read(
    store: &SurrealStore,
    query: &RoadmapQuery,
    now: Timestamp,
    clocks: SignedDuration,
) -> StoreResult<Roadmap> {
    let time = store.transaction_timeout();
    let until = Instant::now() + time / 2;
    store
        .read(|tx| async move {
            let result = async {
                let (plan, roots) = facts(&tx, query, now, until).await?;
                let found = if let Some(date) = query.time.date() {
                    let present = plan.clone().finish(roots.clone());
                    let from = date.checked_sub(clocks).unwrap_or(Timestamp::MIN);
                    let history = plan.history(roots, (from, date), until + time / 4);
                    let history = Box::pin(history).await?;
                    muster_core::dated_roadmap(&present, &history, &query.view, query.time, now)
                } else {
                    muster_core::roadmap(&plan.finish(roots), &query.view, now)
                };
                Ok(found.map_err(StoreError::from)?)
            }
            .await;
            (tx, result)
        })
        .await
}

async fn facts<'a>(
    tx: &'a Tx,
    query: &'a RoadmapQuery,
    now: Timestamp,
    until: Instant,
) -> Result<(Plan<'a>, Roots), Fail> {
    let roots = rows::roots(tx, &query.project).await?;
    let mut plan = Plan::new(tx, &query.project, now, until);
    plan.open_work().await?;
    if let PlanView::Plan {
        under: Some(id), ..
    } = &query.view
    {
        // Before the rest, so that the part asked for is whole if any is.
        plan.add(&BTreeSet::from([id.clone()])).await?;
        plan.climb(BTreeSet::from([id.clone()])).await?;
        if roots.own.is_some() {
            plan.descend(BTreeSet::from([id.clone()])).await?;
        }
    }
    if let Some(root) = &roots.own {
        plan.add(&BTreeSet::from([root.clone()])).await?;
        plan.descend(BTreeSet::from([root.clone()])).await?;
        let tree = plan.walked.clone();
        let outside = plan.own_open(|t| !tree.contains(&t.id));
        plan.climb(outside.clone()).await?;
        let epics = plan.own_open(|t| t.kind == TaskKind::Epic && outside.contains(&t.id));
        plan.descend(epics).await?;
        plan.add_serving().await?;
        plan.links(&outside).await?;
        if let PlanView::Plan {
            under: Some(id), ..
        } = &query.view
        {
            plan.beside(id).await?;
        }
        // Their criteria are the gates of the phases, the epics directly under the root.
        let phases = plan.tasks.values();
        let phases = phases.filter(|t| t.kind == TaskKind::Epic && t.parent.as_ref() == Some(root));
        let phases = phases.map(|t| t.id.clone()).collect();
        plan.gates(&phases).await?;
    }
    Ok((plan, roots))
}

/// A plan's facts as they are read.
#[derive(Clone)]
struct Plan<'a> {
    tx: &'a Tx,
    project: &'a ProjectKey,
    now: Timestamp,
    /// When to read no more of it.
    until: Instant,
    tasks: BTreeMap<TaskId, PlanTask>,
    /// How many of them are open.
    open: usize,
    links: Vec<Link>,
    /// The tasks whose children have been read.
    walked: BTreeSet<TaskId>,
    /// The tasks whose parents have been.
    climbed: BTreeSet<TaskId>,
    cut: BTreeSet<TaskId>,
    truncated: bool,
    /// Whether it works out the display status of the open tasks that it adds, as they are now.
    judges: bool,
}

impl<'a> Plan<'a> {
    fn new(tx: &'a Tx, project: &'a ProjectKey, now: Timestamp, until: Instant) -> Self {
        Self {
            tx,
            project,
            now,
            until,
            tasks: BTreeMap::new(),
            open: 0,
            links: Vec::new(),
            walked: BTreeSet::new(),
            climbed: BTreeSet::new(),
            cut: BTreeSet::new(),
            truncated: false,
            judges: true,
        }
    }

    fn time_is_up(&self) -> bool {
        Instant::now() >= self.until
    }

    /// The project's open tasks that `wanted` holds of.
    fn own_open(&self, wanted: impl Fn(&PlanTask) -> bool) -> BTreeSet<TaskId> {
        let open = self.tasks.values().filter(|t| t.outcome.is_none());
        open.filter(|t| t.id.project == *self.project && wanted(t))
            .map(|t| t.id.clone())
            .collect()
    }

    fn insert(&mut self, task: PlanTask) {
        self.open += usize::from(task.outcome.is_none());
        self.tasks.insert(task.id.clone(), task);
    }

    /// Reads the project's open tasks.
    async fn open_work(&mut self) -> Result<(), Fail> {
        let limit = PROJECT_GRAPH_MAX_TASKS + 1;
        let mut found = Vec::new();
        for status in [Status::InProgress, Status::Blocked, Status::Open] {
            let left = limit - found.len();
            if left == 0 {
                break;
            }
            let stmt = Stmt::new(OPEN_IN_PROJECT)
                .bind(PROJECT, project_record(self.project))
                .bind(STATUS, status.to_string())
                .bind(PAGE, page_of(left));
            found.extend(crate::read::rows(&mut self.tx.run(stmt).await?, 0)?);
        }
        self.truncated |= found.len() == limit;
        found.truncate(PROJECT_GRAPH_MAX_TASKS);
        self.judge(found).await
    }

    /// Adds the open tasks of `found`, rows of [`open_tasks`].
    async fn judge(&mut self, mut found: Vec<serde_json::Value>) -> Result<(), Fail> {
        let mut asks = Vec::with_capacity(found.len());
        for row in &mut found {
            let asked = row.as_object_mut().and_then(|row| row.remove("asks"));
            let key = decode(row["key"].clone())?;
            let asked: u32 = decode(asked.unwrap_or_default())?;
            asks.push((crate::read::task_id(key)?, asked));
        }
        let asks: BTreeMap<TaskId, u32> = asks.into_iter().collect();
        let (tasks, cut) = judge(self.tx, found, self.now, self.until).await?;
        self.truncated |= cut;
        for (task, display) in tasks {
            let mut task = PlanTask::of(&task, None, display);
            task.asks_person = asks.get(&task.id).copied().unwrap_or(0);
            self.insert(task);
        }
        Ok(())
    }

    /// Reads those of `ids` that aren't here yet, as far as there is room.
    async fn add(&mut self, ids: &BTreeSet<TaskId>) -> Result<(), Fail> {
        let new = ids.iter().filter(|id| !self.tasks.contains_key(*id));
        let new: BTreeSet<TaskId> = new.cloned().collect();
        let mut open = Vec::new();
        for (task, _) in rows::tasks(self.tx, &new).await? {
            if task.outcome.is_some() || !self.judges {
                self.insert(task);
            } else {
                open.push(task.id);
            }
        }
        let room = PROJECT_GRAPH_MAX_TASKS.saturating_sub(self.open);
        if open.len() > room {
            self.truncated = true;
            open.truncate(room);
        }
        if open.is_empty() {
            return Ok(());
        }
        let open: Vec<RecordId> = open.iter().map(task_record).collect();
        let stmt = Stmt::new(OPEN_BY_ID).bind(IDS, open);
        let found = crate::read::rows(&mut self.tx.run(stmt).await?, 0)?;
        self.judge(found).await
    }

    /// Reads what is under each of `ring`, a level at a time.
    async fn descend(&mut self, mut ring: BTreeSet<TaskId>) -> Result<(), Fail> {
        for _ in 0..LEVELS {
            ring.retain(|id| self.tasks.contains_key(id) && !self.walked.contains(id));
            if ring.is_empty() {
                return Ok(());
            }
            let mut next = BTreeSet::new();
            for some in rows::parts(&ring) {
                next.extend(self.children(some).await?);
            }
            ring = next;
        }
        self.cut.extend(ring);
        Ok(())
    }

    /// Reads what is directly under each of `of`, and gives it.
    async fn children(&mut self, of: BTreeSet<TaskId>) -> Result<BTreeSet<TaskId>, Fail> {
        let room = MOST_TASKS.saturating_sub(self.tasks.len());
        if room == 0 || self.time_is_up() {
            self.cut.extend(of);
            return Ok(BTreeSet::new());
        }
        let mut links = some_edges(self.tx, Edges::Under, &of, room + 1).await?;
        if links.len() > room {
            // Whose the missing ones are isn't known.
            links.truncate(room);
            self.cut.extend(of.iter().cloned());
        }
        self.walked.extend(of);
        let children: BTreeSet<TaskId> = links.iter().map(|(_, child)| child.clone()).collect();
        self.add(&children).await?;
        for (parent, child) in links {
            self.climbed.insert(child.clone());
            match self.tasks.get_mut(&child) {
                Some(task) => task.parent = Some(parent),
                None => {
                    self.cut.insert(parent);
                }
            }
        }
        Ok(children)
    }

    /// Reads what is under the same parent as `id`, for its position there. All that is in the plan
    /// has been read, but not what is under a task that a run made.
    async fn beside(&mut self, id: &TaskId) -> Result<(), Fail> {
        let parent = self.tasks.get(id).and_then(|task| task.parent.clone());
        if let Some(parent) = parent.filter(|parent| !self.walked.contains(parent)) {
            self.children(BTreeSet::from([parent.clone()])).await?;
            // What is under those hasn't been read, as a plan of a date may need it to be.
            self.walked.remove(&parent);
        }
        Ok(())
    }

    /// Reads what each of `ring` is under, or serves if it is under nothing, up to the top.
    async fn climb(&mut self, mut ring: BTreeSet<TaskId>) -> Result<(), Fail> {
        for _ in 0..LEVELS {
            ring.retain(|id| self.tasks.contains_key(id));
            if ring.is_empty() {
                return Ok(());
            }
            if self.time_is_up() {
                break;
            }
            self.parents(&ring).await?;
            let above = |id: &TaskId| {
                let task = self.tasks.get(id)?;
                task.parent.clone().or_else(|| task.serves.clone())
            };
            let up: BTreeSet<TaskId> = ring.iter().filter_map(above).collect();
            // One that was here may have been read by itself, and its own parent not.
            let seen = |id: &TaskId| self.tasks.contains_key(id) && self.climbed.contains(id);
            let next: BTreeSet<TaskId> = up.into_iter().filter(|id| !seen(id)).collect();
            self.add(&next).await?;
            ring = next;
        }
        self.truncated |= !ring.is_empty();
        Ok(())
    }

    /// Reads the parent of each of `of` whose parent hasn't been read.
    async fn parents(&mut self, of: &BTreeSet<TaskId>) -> Result<(), Fail> {
        let new = of.difference(&self.climbed).cloned().collect();
        for some in rows::parts(&new) {
            for (parent, child) in all_edges(self.tx, Edges::Above, &some).await? {
                if let Some(task) = self.tasks.get_mut(&child) {
                    task.parent = Some(parent);
                }
            }
        }
        self.climbed.extend(new);
        Ok(())
    }

    /// Reads the tasks that runs made for those of the plan, for those, and so on.
    async fn add_serving(&mut self) -> Result<(), Fail> {
        let served = |found: &mut BTreeMap<TaskId, Vec<TaskId>>, rows: Vec<Serving>| {
            for row in rows {
                let (task, of) = row.ids()?;
                found.entry(of).or_default().push(task);
            }
            Ok::<_, Fail>(())
        };
        let mut serving = BTreeMap::new();
        let own = self.serving(serving_in(self.project)).await?;
        self.truncated |= own.len() == MOST_TASKS;
        served(&mut serving, own)?;
        let others = self.tasks.keys().filter(|id| id.project != *self.project);
        let others: Vec<TaskId> = others.cloned().collect();
        for some in others.chunks(SERVED_AT_ONCE) {
            if self.time_is_up() {
                self.truncated = true;
                break;
            }
            let stmt = Stmt::new(SERVING)
                .bind(IDS, records(&some.iter().cloned().collect()))
                .bind(PAGE, page_of(MOST_TASKS));
            served(&mut serving, self.serving(stmt).await?)?;
        }
        let mut of: Vec<TaskId> = self.tasks.keys().cloned().collect();
        let mut new = BTreeSet::new();
        while let Some(id) = of.pop() {
            for task in serving.remove(&id).into_iter().flatten() {
                if !self.tasks.contains_key(&task) && new.insert(task.clone()) {
                    of.push(task);
                }
            }
        }
        if self.tasks.len() + new.len() > MOST_TASKS {
            self.truncated = true;
            return Ok(());
        }
        self.add(&new).await?;
        // One that somebody placed is where it was put, not with the task it serves.
        self.parents(&new).await
    }

    async fn serving(&self, stmt: Stmt) -> Result<Vec<Serving>, Fail> {
        let found = crate::read::rows(&mut self.tx.run(stmt).await?, 0)?;
        found.into_iter().map(decode).collect()
    }

    /// Reads the links that drift is judged by: what blocks the plan's open tasks, and every link
    /// of `outside`, the open tasks it hasn't, which may say where each belongs: so with the task
    /// at its other end, and what that is under.
    async fn links(&mut self, outside: &BTreeSet<TaskId>) -> Result<(), Fail> {
        let open = self.tasks.values().filter(|t| t.outcome.is_none());
        let open: BTreeSet<TaskId> = open.map(|t| t.id.clone()).collect();
        let mut wanted = vec![(Edges::BlockedBy, open)];
        for edges in [
            Edges::Blocks,
            Edges::RelatedFrom,
            Edges::RelatedTo,
            Edges::DuplicatedBy,
            Edges::Duplicates,
        ] {
            wanted.push((edges, outside.clone()));
        }
        let mut found = BTreeSet::new();
        for (edges, of) in wanted {
            for some in rows::parts(&of) {
                if self.time_is_up() {
                    self.truncated = true;
                    break;
                }
                let links = some_edges(self.tx, edges, &some, MOST_LINKS).await?;
                self.truncated |= links.len() == MOST_LINKS;
                found.extend(links.into_iter().map(|(from, to)| (edges.kind(), from, to)));
            }
        }
        let says_where = found.iter().filter(|(_, from, to)| {
            // What blocks a task of the plan says nothing about where that belongs.
            outside.contains(from) || outside.contains(to)
        });
        let ends = says_where.flat_map(|(_, from, to)| [from, to]);
        let ends = ends.filter(|id| !self.tasks.contains_key(*id));
        let ends: BTreeSet<TaskId> = ends.cloned().collect();
        if self.tasks.len() + ends.len() > MOST_TASKS {
            self.truncated = true;
        } else {
            self.add(&ends).await?;
            self.climb(ends).await?;
        }
        found.retain(|(_, from, to)| self.tasks.contains_key(from) && self.tasks.contains_key(to));
        let link = |(kind, from, to): (LinkKind, TaskId, TaskId)| Link::new(kind, from, to);
        let links = found.into_iter().map(link).collect::<Result<_, _>>();
        self.links = links.map_err(|_| crate::read::BadRecord::Key("link"))?;
        Ok(())
    }

    /// Reads the criteria of `epics`.
    async fn gates(&mut self, epics: &BTreeSet<TaskId>) -> Result<(), Fail> {
        let (gates, cut) = gates(self.tx, epics).await?;
        self.truncated |= cut;
        for (id, gate) in gates {
            if let Some(task) = self.tasks.get_mut(&id) {
                task.acceptance = gate;
            }
        }
        Ok(())
    }

    fn finish(self, roots: Roots) -> PlanFacts {
        PlanFacts {
            project: self.project.clone(),
            root: roots.own,
            other_roots: roots.others,
            tasks: self.tasks.into_values().collect(),
            links: self.links,
            cut: self.cut,
            truncated: self.truncated,
        }
    }
}

/// [`SERVING_IN_PROJECT`] for `project`, between a number before its first task's and one after
/// the last it can have.
fn serving_in(project: &ProjectKey) -> Stmt {
    let number = |number: i64| {
        let project = Value::String(project.to_string());
        RecordId::new("task", Array::from(vec![project, number.into_value()]))
    };
    Stmt::new(SERVING_IN_PROJECT)
        .bind(FIRST, number(0))
        .bind(LAST, number(i64::from(u32::MAX) + 1))
        .bind(PAGE, page_of(MOST_TASKS))
}

/// A row of [`SERVING`]: a task that a run made, and the one it serves.
#[derive(Debug, Deserialize)]
struct Serving {
    from_key: (String, u32),
    to_key: (String, u32),
}

impl Serving {
    fn ids(self) -> Result<(TaskId, TaskId), Fail> {
        let task = crate::read::task_id(self.from_key)?;
        Ok((task, crate::read::task_id(self.to_key)?))
    }
}

/// The criteria of `ids`, and whether some were too long to give: those of the first tasks that
/// come to [`GATES`], and a line in the place of the others', since a phase without any would
/// be a standing one.
async fn gates(
    tx: &Tx,
    ids: &BTreeSet<TaskId>,
) -> Result<(BTreeMap<TaskId, Vec<String>>, bool), Fail> {
    #[derive(Deserialize)]
    struct Size {
        size: usize,
    }
    #[derive(Deserialize)]
    struct Text {
        acceptance: Vec<String>,
    }
    if ids.is_empty() {
        return Ok((BTreeMap::new(), false));
    }
    let mut gates = BTreeMap::new();
    let (mut fit, mut held) = (BTreeSet::new(), 0);
    for (id, row) in by_task(tx, Stmt::new(GATE_SIZES).bind(IDS, records(ids))).await? {
        let Size { size } = decode(row)?;
        if held + size <= GATES {
            held += size;
            fit.insert(id);
        } else {
            let instead = format!("the criteria are too long to list: see {id} itself");
            gates.insert(id, vec![instead]);
        }
    }
    let cut = !gates.is_empty();
    for (id, row) in by_task(tx, Stmt::new(GATE_TEXTS).bind(IDS, records(&fit))).await? {
        let Text { acceptance } = decode(row)?;
        gates.insert(id, acceptance);
    }
    Ok((gates, cut))
}

/// Where `id` is in its project's roadmap, for [`crate::Store::show`], whose `links` are its own.
/// None, too, for one with more tasks beside it than a plan is read from.
pub(crate) async fn place(tx: &Tx, id: &TaskId, links: &[Link]) -> Result<Option<Place>, Fail> {
    let is_parent = |l: &&Link| l.kind() == LinkKind::ParentOf && l.to() == id;
    let Some(parent) = links.iter().find(is_parent).map(|l| l.from().clone()) else {
        return Ok(None);
    };
    let stmt = Stmt::new(ROOT).bind(PROJECT, project_record(&id.project));
    let root: Option<RecordId> = tx.run(stmt).await?.take(0)?;
    if root.is_none() {
        return Ok(None);
    }
    let roots = rows::roots(tx, &id.project).await?;
    let Some(root) = &roots.own else {
        return Ok(None);
    };
    // What it is under, up to the root.
    let mut tasks = BTreeMap::new();
    let mut at = parent.clone();
    for _ in 0..LEVELS {
        if at == *root || tasks.contains_key(&at) {
            break;
        }
        let ring = BTreeSet::from([at.clone()]);
        let above = all_edges(tx, Edges::Above, &ring).await?;
        let Some((mut task, _)) = rows::tasks(tx, &ring).await?.pop() else {
            return Ok(None);
        };
        task.parent = above.into_iter().next().map(|(parent, _)| parent);
        let up = task.parent.clone().or_else(|| task.serves.clone());
        tasks.insert(at, task);
        let Some(up) = up else {
            return Ok(None);
        };
        at = up;
    }
    if at != *root {
        return Ok(None);
    }
    let of = BTreeSet::from([parent.clone()]);
    let beside = all_edges(tx, Edges::Under, &of).await?;
    if beside.len() > MOST_TASKS {
        return Ok(None);
    }
    let mut wanted: BTreeSet<TaskId> = beside.into_iter().map(|(_, child)| child).collect();
    wanted.insert(root.clone());
    for (mut task, _) in rows::tasks(tx, &wanted).await? {
        if task.id != *root {
            task.parent = Some(parent.clone());
        }
        tasks.entry(task.id.clone()).or_insert(task);
    }
    // The phase is the task itself, or the last one below the root on the way up.
    let phase = tasks
        .values()
        .find(|t| t.parent.as_ref() == Some(root) && (parent != *root || t.id == *id));
    if let Some(phase) = phase.map(|t| t.id.clone()) {
        let (gates, _) = gates(tx, &BTreeSet::from([phase])).await?;
        for (id, gate) in gates {
            if let Some(task) = tasks.get_mut(&id) {
                task.acceptance = gate;
            }
        }
    }
    let facts = PlanFacts {
        project: id.project.clone(),
        root: roots.own,
        other_roots: roots.others,
        tasks: tasks.into_values().collect(),
        links: Vec::new(),
        cut: BTreeSet::new(),
        truncated: false,
    };
    Ok(muster_core::place_of(&facts, id))
}

#[cfg(test)]
#[path = "view_tests.rs"]
mod tests;
