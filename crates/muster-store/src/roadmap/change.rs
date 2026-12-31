//! [`crate::Store::change_roadmap`]: the facts a request is decided on, and its one commit.
//!
//! - **The facts** are what [`PlanFacts`] lists for [`decide_roadmap`], read whole or not at all:
//!   a change can't be decided on a part of them.
//! - **The walks lock what they reach** ([`rows::lock`]), as a link's does (docs/concurrency.md,
//!   "Why the walk's locks are enough"): up from each task a request names, for `parent_of`, and
//!   forward from the tasks of a replace, for `blocks`. Up is as good as a link's walk down,
//!   and far shorter: the first edge on the way up that this commit can't see arrives at a task
//!   that it did reach, and whoever added that edge wrote both its ends. What is under a task
//!   that is replaced is locked too, so no work is put or reopened there meanwhile.
//! - **Each task is written by one statement**, whatever a request does to it. A commit's change
//!   set holds a task once for every `UPDATE` of it, whole, so that is also what lets
//!   [`refuse_too_large`] know how large the commit is before it writes: past the SDK's limit on
//!   a reply, no reader of the feed could get past it (docs/concurrency.md, "How `muster-store`
//!   talks to SurrealDB").
//! - **Events** are in the order `MemStore` writes them, task by task: a root's `created` and
//!   `placed`, then each moved task's `placed`, a phase's `edited`, the links' `linked`, and last a
//!   replaced task's `closed` and its report's `note_added`.

use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use muster_core::{
    Adopt, AgentId, Closure, Credential, DEFAULT_GATE, Destination, EventVerb, HolderAction,
    HolderDecision, Link, LinkKind, NoteKind, Outcome, PlanFacts, PlanRun, Priority,
    ROADMAP_MAX_CHANGES, Rank, Revision, RoadmapChange, RoadmapDecision, RoadmapError, RootEpic,
    Run, Task, TaskId, TaskKind, TaskState, assess, decide_holder_action, decide_roadmap,
};
use serde::Deserialize;
use serde_json::{Value as Json, json};
use surrealdb::types::{Object, SurrealValue, Value};

use super::rows::{self, Edges, Roots, all_edges, by_task, link};
use super::{RoadmapChanged, RoadmapWrite};
use crate::commit::{
    Commit, Loaded, Place, decode_loaded, last_claim_value, load, same_commit, state_json, wire,
};
use crate::read::{decode, project_record, records, rows as rows_of, task_id, task_record};
use crate::run::{run_events, void_rounds};
use crate::surreal::{Fail, Param, Stmt, SurrealStore, Tx};
use crate::write::{created_json, insert, link_json, relate_all};
use crate::{NewTask, Respond, StoreError, StoreResult, WriteContext, Written};

const IDS: Param = Param::new("ids");
const PROJECT: Param = Param::new("project");
const TASK: Param = Param::new("task");
const ROWS: Param = Param::new("rows");

/// The project's epics under nothing, for a root that adopts them all. It reads every task of the
/// project, once in a plan's life.
const TOP_EPICS: &str = "SELECT VALUE record::id(id) FROM task \
    WHERE project = $project AND kind = 'epic' AND count(<-parent_of) = 0";
/// Whether each epic has criteria, not what they say.
const CRITERIA: &str = "SELECT record::id(id) AS key, array::len(acceptance) AS size FROM $ids";
/// Who holds a task, and where its run stands.
const HELD: &str = "SELECT record::id(id) AS key, claim.agent AS holder, \
    procedure.{ step, round, rounds, ended } AS run FROM $ids";
/// A task to close, without what can be large but the reason it is blocked for.
const CLOSING: &str = concat!(
    "SELECT *, ",
    crate::procedure::procedure_fields!(),
    "record::id(id) AS key, [] AS blocker_statuses, [] AS parent_defer OMIT ",
    crate::procedure::large_fields!(),
    " FROM $ids"
);
const REVISIONS: &str = "SELECT record::id(id) AS key, rev FROM $ids";
/// How many bytes each task takes, as the change feed holds it.
const SIZES: &str = "SELECT VALUE bytes::len(encoding::cbor::encode($this)) FROM $ids";

const NAME_ROOT: &str = "UPDATE ONLY $project SET roadmap = $task RETURN NONE";
const BUMP: &str = "FOR $row IN $rows { UPDATE ONLY $row.id SET rev = $row.rev RETURN NONE; }";
const PLACE: &str = "FOR $row IN $rows { UPDATE ONLY $row.id SET rank = $row.rank, \
    acceptance = $row.gate ?? acceptance, rev = $row.rev RETURN NONE; }";
/// As a close settles a task nobody holds, with the run it leaves, if it had a live one.
const CLOSE: &str = "FOR $row IN $rows { UPDATE ONLY $row.id SET status = 'closed', \
    claim = NONE, blocked = NONE, outcome = $row.outcome, report = $row.report, \
    last_claim = $row.last_claim, procedure = $row.run ?? procedure, rank = $row.rank, \
    acceptance = $row.gate ?? acceptance, rev = $row.rev RETURN NONE; }";
const TAKE_OUT: &str = "DELETE $ids<-parent_of RETURN NONE";
const EVENTS: &str = "INSERT INTO event $rows RETURN NONE";
const NOTES: &str = "INSERT INTO note $rows RETURN NONE";

/// How many rows one statement writes, and how many tasks one measures.
const BATCH: usize = 256;

pub(crate) async fn change_roadmap(
    store: &SurrealStore,
    ctx: &WriteContext,
    write: &RoadmapWrite,
    respond: Respond<'_, RoadmapChanged>,
) -> StoreResult<Written<RoadmapChanged>> {
    // Half of the limit, as an import's commit is held to.
    let most = store.max_reply() / 2;
    let changed = |decision| RoadmapChanged {
        write: write.clone(),
        decision,
    };
    if write.dry_run {
        let decision = store
            .read(|tx| async move {
                let result = async {
                    let prepared = prepare(&tx, ctx, write, most).await?;
                    Ok(prepared.decision)
                }
                .await;
                (tx, result)
            })
            .await?;
        return Ok(Written::Fresh(changed(decision)));
    }
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                let prepared = prepare(&tx, ctx, write, most).await?;
                if !prepared.decision.is_empty() {
                    commit(&tx, ctx, write, &prepared).await?;
                }
                Ok(changed(prepared.decision))
            }
            .await;
            (tx, result)
        })
        .await
}

/// What a request's commit is made from.
struct Prepared {
    decision: RoadmapDecision,
    /// Each task the commit writes but a root it creates, with its revision before.
    revs: BTreeMap<TaskId, Revision>,
    /// The rank each of those has before, where the facts have it.
    ranks: BTreeMap<TaskId, Option<Rank>>,
    /// The tasks to close, as they are.
    closing: BTreeMap<TaskId, Loaded>,
}

async fn prepare(
    tx: &Tx,
    ctx: &WriteContext,
    write: &RoadmapWrite,
    most: u64,
) -> Result<Prepared, Fail> {
    let (facts, next, mut revs) = facts(tx, write).await?;
    let launcher = write
        .launcher
        .as_deref()
        .filter(|_| !crate::planted("launcher"));
    let decision = decide_roadmap(&facts, &next, &write.request, launcher, ctx.now)
        .map_err(StoreError::from)?;
    let closed: BTreeSet<TaskId> = decision.closed.iter().cloned().collect();
    let closing = closing(tx, &closed).await?;

    let mut written: BTreeSet<TaskId> = closed.clone();
    written.extend(decision.root.iter().map(|root| root.epic.id.clone()));
    written.extend(decision.gated.iter().cloned());
    for placed in &decision.placed {
        let parents = [&placed.before.parent, &placed.after.parent];
        if !crate::planted("parents") {
            written.extend(parents.into_iter().flatten().cloned());
        }
        written.insert(placed.task.clone());
    }
    for link in &decision.links {
        written.extend([link.from().clone(), link.to().clone()]);
    }
    // What waited for a task that closes, and what one served, as any close bumps them.
    let waited = all_edges(tx, Edges::Blocks, &closed).await?;
    if !crate::planted("waited") {
        written.extend(waited.into_iter().map(|(_, to)| to));
    }
    let served = closing.values().filter_map(|l| l.task.serves.as_ref());
    written.extend(served.map(|serves| serves.task.clone()));
    if decision.root.as_ref().is_some_and(|root| root.created) {
        written.remove(&next);
    }

    let unread = written.iter().filter(|id| !revs.contains_key(*id));
    let unread: BTreeSet<TaskId> = unread.cloned().collect();
    if !unread.is_empty() {
        #[derive(Deserialize)]
        struct Row {
            rev: Revision,
        }
        let stmt = Stmt::new(REVISIONS).bind(IDS, records(&unread));
        for (id, row) in by_task(tx, stmt).await? {
            revs.insert(id, decode::<Row>(row)?.rev);
        }
    }
    revs.retain(|id, _| written.contains(id));
    refuse_too_large(tx, &written, most).await?;
    Ok(Prepared {
        ranks: facts.tasks.into_iter().map(|t| (t.id, t.rank)).collect(),
        decision,
        revs,
        closing,
    })
}

/// Refuses a commit whose tasks come to more than `most` bytes.
async fn refuse_too_large(tx: &Tx, written: &BTreeSet<TaskId>, most: u64) -> Result<(), Fail> {
    let written: Vec<_> = written.iter().map(task_record).collect();
    let mut held = 0_u64;
    for some in written.chunks(BATCH) {
        let stmt = Stmt::new(SIZES).bind(IDS, some.to_vec());
        let sizes: Vec<i64> = tx.run(stmt).await?.take(0)?;
        let sizes = sizes.into_iter().filter_map(|n| u64::try_from(n).ok());
        held = held.saturating_add(sizes.sum());
        if held > most && !crate::planted("size") {
            return Err(StoreError::from(RoadmapError::TooLarge { most }).into());
        }
    }
    Ok(())
}

/// The tasks of `ids`, each with what closing it depends on. One with a live run is read whole,
/// since its run is written again.
async fn closing(tx: &Tx, ids: &BTreeSet<TaskId>) -> Result<BTreeMap<TaskId, Loaded>, Fail> {
    let mut found = BTreeMap::new();
    if ids.is_empty() {
        return Ok(found);
    }
    let stmt = Stmt::new(CLOSING).bind(IDS, records(ids));
    for (id, row) in by_task(tx, stmt).await? {
        let Json::Object(mut fields) = row else {
            return Err(crate::read::BadRecord::NotObject.into());
        };
        crate::procedure::without_large_fields(&mut fields);
        let mut loaded = decode_loaded(Json::Object(fields))?;
        if live(&loaded.task).is_some() {
            loaded = load(tx, &id).await?;
        }
        found.insert(id, loaded);
    }
    Ok(found)
}

fn live(task: &Task) -> Option<&Run> {
    task.procedure.as_deref().filter(|run| run.ended.is_none())
}

// ---------------------------------------------------------------------------------------------
// The facts
// ---------------------------------------------------------------------------------------------

/// The tasks a request names, by what is read of each.
#[derive(Default)]
struct Named {
    /// All of them.
    all: BTreeSet<TaskId>,
    /// Those it moves.
    moved: BTreeSet<TaskId>,
    /// Those it replaces.
    old: BTreeSet<TaskId>,
    /// Both sides of its replaces.
    linked: BTreeSet<TaskId>,
}

impl Named {
    /// Of `write`, with the project's root and, for a root that adopts all, `tops`.
    fn of(write: &RoadmapWrite, root: Option<&TaskId>, tops: BTreeSet<TaskId>) -> Self {
        let mut named = Self::default();
        named.all.extend(root.cloned());
        named.moved.extend(tops);
        for change in &write.request.changes {
            match change {
                RoadmapChange::Root { epic, adopt } => {
                    if let RootEpic::Existing(id) = epic {
                        named.all.insert(id.clone());
                    }
                    if let Adopt::These(ids) = adopt {
                        named.moved.extend(ids.iter().cloned());
                    }
                }
                RoadmapChange::Place { task, to } => {
                    named.moved.insert(task.clone());
                    match to {
                        Destination::Under(id)
                        | Destination::Before(id)
                        | Destination::After(id) => {
                            named.all.insert(id.clone());
                        }
                        Destination::Out => {}
                    }
                }
                RoadmapChange::Replace { old, with } => {
                    named.old.extend(old.iter().cloned());
                    named.moved.extend(with.iter().cloned());
                    named.linked.extend(old.iter().chain(with).cloned());
                }
            }
        }
        named.all.extend(named.moved.iter().cloned());
        named.all.extend(named.old.iter().cloned());
        named
    }
}

/// What [`PlanFacts`] lists for a request, with the id a new root gets and the revision of each
/// task read.
async fn facts(
    tx: &Tx,
    write: &RoadmapWrite,
) -> Result<(PlanFacts, TaskId, BTreeMap<TaskId, Revision>), Fail> {
    let roots = rows::roots(tx, &write.project).await?;
    let changes = &write.request.changes;
    // Refused for what the request is, whatever the plan is, so nothing is read for it.
    if write.launcher.is_some() || changes.len() > ROADMAP_MAX_CHANGES {
        let next = roots.next.clone();
        return Ok((bare(write, roots), next, BTreeMap::new()));
    }
    let adopts_all = |change: &RoadmapChange| {
        let RoadmapChange::Root { adopt, .. } = change else {
            return false;
        };
        *adopt == Adopt::All
    };
    let tops = if changes.iter().any(adopts_all) {
        let stmt = Stmt::new(TOP_EPICS).bind(PROJECT, project_record(&write.project));
        let found = rows_of(&mut tx.run(stmt).await?, 0)?;
        let found = found.into_iter().map(|key| Ok(task_id(decode(key)?)?));
        found.collect::<Result<_, Fail>>()?
    } else {
        BTreeSet::new()
    };
    let named = Named::of(write, roots.own.as_ref(), tops);
    let mut reads = Reads {
        tx,
        locks: !write.dry_run,
        read: named.all.clone(),
        parents: BTreeMap::new(),
        links: BTreeSet::new(),
    };
    let above = reads.above(&named.all).await?;
    let _ = reads.under(&above).await?;
    if !named.old.is_empty() {
        let whole = named.old.union(&named.moved).cloned().collect();
        reads.all_under(whole).await?;
        reads.links(&named.linked).await?;
    }
    reads.finish(write, roots, &named).await
}

/// A project's plan with no task in it.
fn bare(write: &RoadmapWrite, roots: Roots) -> PlanFacts {
    PlanFacts {
        project: write.project.clone(),
        root: roots.own,
        other_roots: roots.others,
        tasks: Vec::new(),
        links: Vec::new(),
        cut: BTreeSet::new(),
        truncated: false,
    }
}

/// The reads of a request's facts.
struct Reads<'t> {
    tx: &'t Tx,
    /// Whether the walks lock what they reach: not for a dry run, whose transaction only reads.
    locks: bool,
    /// The tasks to read.
    read: BTreeSet<TaskId>,
    /// What each is under, of those whose parent was read.
    parents: BTreeMap<TaskId, TaskId>,
    links: BTreeSet<(LinkKind, TaskId, TaskId)>,
}

impl Reads<'_> {
    async fn lock(&self, ids: &BTreeSet<TaskId>) -> Result<(), Fail> {
        if self.locks && !crate::planted("locks") {
            rows::lock(self.tx, ids).await?;
        }
        Ok(())
    }

    /// `of` and what each is under, up to the top.
    async fn above(&mut self, of: &BTreeSet<TaskId>) -> Result<BTreeSet<TaskId>, Fail> {
        let mut found = of.clone();
        let mut locked = BTreeSet::new();
        let mut ring = of.clone();
        while !ring.is_empty() {
            let mut up = BTreeSet::new();
            for (parent, child) in all_edges(self.tx, Edges::Above, &ring).await? {
                self.parents.insert(child, parent.clone());
                up.insert(parent);
            }
            // One that the request names is locked as well, if something named is under it.
            let new = up.difference(&locked).cloned().collect();
            self.lock(&new).await?;
            locked.extend(new);
            ring = up.difference(&found).cloned().collect();
            found.extend(ring.iter().cloned());
        }
        self.read.extend(found.iter().cloned());
        Ok(found)
    }

    /// What is directly under each of `of`.
    async fn under(&mut self, of: &BTreeSet<TaskId>) -> Result<BTreeSet<TaskId>, Fail> {
        let mut found = BTreeSet::new();
        for (parent, child) in all_edges(self.tx, Edges::Under, of).await? {
            self.parents.insert(child.clone(), parent);
            found.insert(child);
        }
        self.read.extend(found.iter().cloned());
        Ok(found)
    }

    /// Everything under each of `ring`, however deep.
    async fn all_under(&mut self, mut ring: BTreeSet<TaskId>) -> Result<(), Fail> {
        let mut seen = BTreeSet::new();
        while !ring.is_empty() {
            self.lock(&ring).await?;
            seen.extend(ring.iter().cloned());
            let under = self.under(&ring).await?;
            ring = under.difference(&seen).cloned().collect();
        }
        Ok(())
    }

    /// The `blocks` and `relates_to` links of `of`, the tasks at their other ends with what
    /// each is under, and every `blocks` link on a way forward from `of`.
    async fn links(&mut self, of: &BTreeSet<TaskId>) -> Result<(), Fail> {
        let mut ends = BTreeSet::new();
        for edges in [
            Edges::BlockedBy,
            Edges::Blocks,
            Edges::RelatedFrom,
            Edges::RelatedTo,
        ] {
            for (from, to) in all_edges(self.tx, edges, of).await? {
                ends.extend([from.clone(), to.clone()]);
                self.links.insert((edges.kind(), from, to));
            }
        }
        for (parent, child) in all_edges(self.tx, Edges::Above, &ends).await? {
            self.parents.insert(child, parent);
        }
        self.read.extend(ends);
        let mut seen = BTreeSet::new();
        let mut ring = of.clone();
        while !ring.is_empty() {
            self.lock(&ring).await?;
            seen.extend(ring.iter().cloned());
            let mut next = BTreeSet::new();
            for (from, to) in all_edges(self.tx, Edges::Blocks, &ring).await? {
                if !seen.contains(&to) {
                    next.insert(to.clone());
                }
                self.links.insert((LinkKind::Blocks, from, to));
            }
            ring = next;
        }
        Ok(())
    }

    /// The tasks themselves, with what a decision asks of some of them.
    async fn finish(
        self,
        write: &RoadmapWrite,
        roots: Roots,
        named: &Named,
    ) -> Result<(PlanFacts, TaskId, BTreeMap<TaskId, Revision>), Fail> {
        #[derive(Deserialize)]
        struct Criteria {
            size: usize,
        }
        #[derive(Deserialize)]
        struct Held {
            holder: Option<AgentId>,
            run: Option<Standing>,
        }
        #[derive(Deserialize)]
        struct Standing {
            step: String,
            round: u32,
            rounds: BTreeMap<String, u32>,
            ended: Option<String>,
        }
        let mut tasks = BTreeMap::new();
        let mut revs = BTreeMap::new();
        for (mut task, rev) in rows::tasks(self.tx, &self.read).await? {
            task.parent = self.parents.get(&task.id).cloned();
            revs.insert(task.id.clone(), rev);
            tasks.insert(task.id.clone(), task);
        }
        let epics = tasks.values().filter(|t| t.kind == TaskKind::Epic);
        let epics: BTreeSet<TaskId> = epics.map(|t| t.id.clone()).collect();
        let stmt = Stmt::new(CRITERIA).bind(IDS, records(&epics));
        for (id, row) in by_task(self.tx, stmt).await? {
            let some = decode::<Criteria>(row)?.size.min(1);
            if let Some(task) = tasks.get_mut(&id) {
                // Whether there are any is all that a decision asks.
                task.acceptance = vec![String::new(); some];
            }
        }
        if !named.old.is_empty() {
            let stmt = Stmt::new(HELD).bind(IDS, records(&named.old));
            for (id, row) in by_task(self.tx, stmt).await? {
                let held: Held = decode(row)?;
                if let Some(task) = tasks.get_mut(&id) {
                    task.holder = held.holder;
                    let live = held.run.filter(|run| run.ended.is_none());
                    task.run = live.map(|run| PlanRun {
                        step: run.step,
                        round: run.round,
                        past_first: run.rounds.len() > 1,
                    });
                }
            }
        }
        let of_kind = |kind| match kind {
            LinkKind::Blocks => Edges::Blocks,
            _ => Edges::RelatedTo,
        };
        let links = self.links.into_iter();
        let links = links.map(|(kind, from, to)| link(of_kind(kind), from, to));
        let next = roots.next.clone();
        let facts = PlanFacts {
            tasks: tasks.into_values().collect(),
            links: links.collect::<Result<_, _>>()?,
            ..bare(write, roots)
        };
        Ok((facts, next, revs))
    }
}

// ---------------------------------------------------------------------------------------------
// The commit
// ---------------------------------------------------------------------------------------------

/// The revisions, events and notes of the commit as they come together.
struct Records<'c> {
    ctx: &'c WriteContext,
    by: Commit,
    /// Each task the commit writes, with its revision after it.
    revs: BTreeMap<TaskId, u32>,
    /// The next `task_seq` of each.
    seqs: BTreeMap<TaskId, u16>,
    events: Vec<Object>,
    notes: Vec<Object>,
}

impl Records<'_> {
    fn rev(&self, id: &TaskId) -> Result<u32, Fail> {
        let rev = self.revs.get(id).copied();
        rev.ok_or_else(|| ChangeFailure::Unread(id.clone()).into())
    }

    fn seq(&mut self, id: &TaskId) -> Result<u16, Fail> {
        let next = self.seqs.entry(id.clone()).or_insert(0);
        let seq = *next;
        *next = seq.checked_add(1).ok_or(ChangeFailure::EventPlaces)?;
        Ok(seq)
    }

    /// What an event and a note have alike: the task and the place in its history.
    fn row(&self, id: &TaskId, seq: u16) -> Result<Object, Fail> {
        let mut row = Object::new();
        row.insert("task", task_record(id));
        row.insert("task_rev", self.rev(id)?);
        row.insert("task_seq", seq);
        Ok(row)
    }

    fn event(
        &mut self,
        id: &TaskId,
        verb: EventVerb,
        before: Option<Json>,
        after: Option<Json>,
    ) -> Result<(), Fail> {
        let seq = self.seq(id)?;
        let mut row = self.row(id, seq)?;
        row.insert("actor", self.ctx.agent.to_string());
        row.insert("machine", self.ctx.agent.machine().to_string());
        row.insert("verb", verb.as_str().to_owned());
        row.insert("at", self.by.at);
        // Whole, so that a `null` inside is stored as `NULL` and keeps its key.
        if let Some(before) = before {
            row.insert("before", before.into_value());
        }
        if let Some(after) = after {
            row.insert("after", after.into_value());
        }
        self.events.push(row);
        Ok(())
    }

    /// A note and its `note_added` event, at one place.
    fn note(&mut self, id: &TaskId, kind: NoteKind, body: &str) -> Result<(), Fail> {
        let seq = self.seqs.get(id).copied().unwrap_or(0);
        let mut row = self.row(id, seq)?;
        row.insert("author", self.ctx.agent.to_string());
        row.insert("kind", wire(&kind)?);
        row.insert("body", body.to_owned());
        row.insert("created_at", self.by.at);
        self.notes.push(row);
        let after = json!({"kind": kind, "author": self.ctx.agent});
        self.event(id, EventVerb::NoteAdded, None, Some(after))
    }
}

/// Writes what was decided.
async fn commit(
    tx: &Tx,
    ctx: &WriteContext,
    write: &RoadmapWrite,
    prepared: &Prepared,
) -> Result<(), Fail> {
    let Prepared { decision, revs, .. } = prepared;
    let reason = &write.request.reason;
    let after = |(id, rev): (&TaskId, &Revision)| {
        let rev = rev.next().ok_or(ChangeFailure::Revisions)?;
        Ok::<_, Fail>((id.clone(), rev.get()))
    };
    let mut records = Records {
        ctx,
        by: Commit::agent(ctx)?,
        revs: revs.iter().map(after).collect::<Result<_, _>>()?,
        seqs: BTreeMap::new(),
        events: Vec::new(),
        notes: Vec::new(),
    };
    if let Some(root) = &decision.root {
        let id = &root.epic.id;
        if root.created {
            let epic = new_epic(write, root.epic.title.clone());
            let issued = insert(tx, &epic, None, Some(&ctx.agent)).await?;
            if issued != *id {
                return Err(ChangeFailure::Number(issued).into());
            }
            records.revs.insert(id.clone(), Revision::FIRST.get());
            let created = created_json(&epic);
            records.event(id, EventVerb::Created, None, Some(created))?;
        }
        let stmt = Stmt::new(NAME_ROOT)
            .bind(PROJECT, project_record(&write.project))
            .bind(TASK, task_record(id));
        tx.run(stmt).await?;
        let (before, after) = root.event(reason);
        records.event(id, EventVerb::Placed, Some(before), Some(after))?;
    }
    for placed in &decision.placed {
        let (before, after) = placed.event(reason);
        records.event(&placed.task, EventVerb::Placed, Some(before), Some(after))?;
    }
    for id in &decision.gated {
        let gate = |criteria: &[&str]| Some(json!({"acceptance": criteria}));
        records.event(id, EventVerb::Edited, gate(&[]), gate(&[DEFAULT_GATE]))?;
    }
    for link in &decision.links {
        for end in [link.from(), link.to()] {
            records.event(end, EventVerb::Linked, None, Some(link_json(link)))?;
        }
    }
    tx.wrote_feed();
    edges(tx, decision).await?;
    let mut void = Vec::new();
    let closed = close(tx, prepared, reason.as_str(), &mut records, &mut void).await?;
    write_tasks(tx, prepared, &records, closed).await?;
    for (sql, all) in [(EVENTS, records.events), (NOTES, records.notes)] {
        for some in all.chunks(BATCH) {
            tx.run(Stmt::new(sql).bind(ROWS, some.to_vec())).await?;
        }
    }
    // Last, as it writes tasks of its own: a replaced task's run may await one. If that is among
    // those written here, it has a second revision, with an event of its own.
    for awaited in void {
        if !crate::planted("void") {
            void_rounds(tx, &records.by, Some(awaited), None).await?;
        }
    }
    Ok(())
}

/// The root a request creates: an epic with a title and nothing else.
fn new_epic(write: &RoadmapWrite, title: muster_core::Title) -> NewTask {
    NewTask {
        project: write.project.clone(),
        title,
        body: String::new(),
        kind: TaskKind::Epic,
        priority: Priority::DEFAULT,
        labels: BTreeSet::new(),
        acceptance: Vec::new(),
        files: Vec::new(),
        blocks: Vec::new(),
        parent: None,
    }
}

/// Moves the tasks from epic to epic, and adds the links.
async fn edges(tx: &Tx, decision: &RoadmapDecision) -> Result<(), Fail> {
    let moved = || {
        let placed = decision.placed.iter();
        placed.filter(|p| p.before.parent != p.after.parent)
    };
    let out = moved().filter(|p| p.before.parent.is_some());
    let out: Vec<_> = out.map(|p| task_record(&p.task)).collect();
    if !out.is_empty() {
        tx.run(Stmt::new(TAKE_OUT).bind(IDS, out)).await?;
    }
    let under = moved().filter_map(|p| {
        let parent = p.after.parent.clone()?;
        Some(link(Edges::Under, parent, p.task.clone()))
    });
    let under: Vec<Link> = under.collect::<Result<_, _>>()?;
    for kind in [LinkKind::ParentOf, LinkKind::Blocks, LinkKind::RelatesTo] {
        let links = under.iter().chain(&decision.links);
        let links: Vec<&Link> = links.filter(|l| l.kind() == kind).collect();
        for some in links.chunks(BATCH) {
            relate_all(tx, kind, some).await?;
        }
    }
    Ok(())
}

/// Closes the replaced tasks: their events, and the rows to write them with. A run one still
/// has is at its first step, and ends as abandoned; `void` gets the task it awaited.
async fn close(
    tx: &Tx,
    prepared: &Prepared,
    reason: &str,
    records: &mut Records<'_>,
    void: &mut Vec<TaskId>,
) -> Result<Vec<Object>, Fail> {
    let mut closed = Vec::new();
    for id in &prepared.decision.closed {
        let loaded = prepared.closing.get(id);
        let loaded = loaded.ok_or_else(|| ChangeFailure::Unread(id.clone()))?;
        let old = &loaded.task;
        let now: Timestamp = records.by.now;
        let decided = decide_holder_action(
            HolderAction::Close(Outcome::Superseded),
            &Credential::NoToken,
            old,
            assess(&loaded.facts(now)),
            now,
        );
        let HolderDecision::Apply { last_claim, .. } = decided.map_err(StoreError::from)? else {
            return Err(ChangeFailure::Decision.into());
        };
        let abandoned = live(old).and_then(Run::abandon);
        let run = abandoned.as_ref().map(|change| change.run.clone());
        let new = same_commit(old, |parts| {
            parts.state = TaskState::Closed(Closure {
                outcome: Outcome::Superseded,
                report: Some(reason.to_owned()),
            });
            parts.last_claim = last_claim;
            if let Some(run) = run {
                parts.procedure = Some(Box::new(run));
            }
        })?;
        let mut row = Object::new();
        row.insert("id", task_record(id));
        row.insert("rev", records.rev(id)?);
        row.insert("rank", rank_after(prepared, id));
        if prepared.decision.gated.contains(id) {
            row.insert("gate", vec![DEFAULT_GATE.to_owned()]);
        }
        row.insert("outcome", wire(&Outcome::Superseded)?);
        row.insert("report", reason.to_owned());
        row.insert("last_claim", last_claim_value(new.last_claim())?);
        if let Some(change) = abandoned {
            row.insert("run", wire(&change.run)?.into_value());
            let mut place = Place {
                task: id.clone(),
                rev: records.rev(id)?,
                seq: records.seqs.get(id).copied().unwrap_or(0),
            };
            run_events(tx, &records.by, &mut place, live(old), &change).await?;
            records.seqs.insert(id.clone(), place.seq);
            void.extend(change.void);
        }
        closed.push(row);
        let (was, is) = (state_json(old), state_json(&new));
        records.event(id, EventVerb::Closed, Some(was), Some(is))?;
        records.note(id, NoteKind::Report, reason)?;
    }
    Ok(closed)
}

/// A task's rank once the request is written, as its field holds it.
fn rank_after(prepared: &Prepared, id: &TaskId) -> Value {
    let placed = prepared.decision.placed.iter().find(|p| p.task == *id);
    let rank = match placed {
        Some(placed) => placed.after.rank.as_ref(),
        None => prepared.ranks.get(id).and_then(Option::as_ref),
    };
    rank.map_or(Value::None, |rank| rank.as_str().to_owned().into_value())
}

/// Writes every task but those of `closed`, whose rows are ready, each once.
async fn write_tasks(
    tx: &Tx,
    prepared: &Prepared,
    records: &Records<'_>,
    closed: Vec<Object>,
) -> Result<(), Fail> {
    let decision = &prepared.decision;
    let placed: BTreeSet<&TaskId> = decision.placed.iter().map(|p| &p.task).collect();
    let gated: BTreeSet<&TaskId> = decision.gated.iter().collect();
    let closing: BTreeSet<&TaskId> = decision.closed.iter().collect();
    let (mut bumped, mut changed) = (Vec::new(), Vec::new());
    for id in prepared.revs.keys().filter(|id| !closing.contains(id)) {
        let mut row = Object::new();
        row.insert("id", task_record(id));
        row.insert("rev", records.rev(id)?);
        if placed.contains(id) || gated.contains(id) {
            row.insert("rank", rank_after(prepared, id));
            if gated.contains(id) {
                row.insert("gate", vec![DEFAULT_GATE.to_owned()]);
            }
            changed.push(row);
        } else {
            bumped.push(row);
        }
    }
    if crate::planted("root_rev") {
        bumped.retain(|row| {
            let root = decision
                .root
                .as_ref()
                .map(|r| task_record(&r.epic.id).into_value());
            row.get("id").cloned() != root
        });
    }
    let twice = if crate::planted("twice") {
        changed.clone()
    } else {
        Vec::new()
    };
    for (sql, all) in [
        (BUMP, twice),
        (BUMP, bumped),
        (PLACE, changed),
        (CLOSE, closed),
    ] {
        for some in all.chunks(BATCH) {
            tx.run(Stmt::new(sql).bind(ROWS, some.to_vec())).await?;
        }
    }
    Ok(())
}

/// What can't happen unless a decision names what wasn't read, or a counter ran out: the source
/// of a [`StoreError::Unavailable`], never a refusal of the request.
#[derive(Debug, thiserror::Error)]
enum ChangeFailure {
    /// A task to write that no read gave.
    #[error("a change of {0}, which wasn't read")]
    Unread(TaskId),
    /// A close of a task nobody holds that was decided as something else.
    #[error("a close of a free task that was decided as something else")]
    Decision,
    /// The project issued another number than the one its counter showed.
    #[error("the new root was numbered {0}")]
    Number(TaskId),
    #[error("the revisions ran out")]
    Revisions,
    #[error("a commit's events about one task outran task_seq")]
    EventPlaces,
}

impl From<ChangeFailure> for Fail {
    fn from(e: ChangeFailure) -> Self {
        Self::Store(StoreError::Unavailable(Box::new(e)))
    }
}
