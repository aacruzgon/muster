//! One file, one keyed transaction. Keep source line numbers through graph checks,
//! including checks that see writes made by earlier lines of the same file.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use muster_core::{EventVerb, Link, LinkKind, Note, Outcome, Project, ProjectKey, Task, TaskId};
use serde_json::json;
use surrealdb::types::{Object, SurrealValue, Value};

use crate::commit::{task_record, wire};
use crate::meta::{project_record, projects_in};
use crate::surreal::{Fail, Param, Stmt, Tx, to_datetime};
use crate::{StoreError, StoreResult, WriteContext, write};

/// The decoded lines of one export, each with its one-based file position.
#[derive(Debug, Default)]
pub struct ImportFile {
    /// Projects to create.
    pub projects: Vec<(usize, Project)>,
    /// Tasks with live and former claims removed.
    pub tasks: Vec<(usize, Task)>,
    /// Notes in the order exported.
    pub notes: Vec<(usize, Note)>,
    /// Links, including those to other projects.
    pub links: Vec<(usize, Link)>,
}

/// The part of the import report that depends on the database.
#[derive(Debug, Default)]
pub struct Imported {
    /// Newly written links.
    pub links: u32,
    /// Links waiting for a task outside the imported projects.
    pub skipped_links: Vec<Link>,
}

/// A line the transaction refused.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ImportError {
    /// The project already exists, or appears twice.
    #[error("project {0} already exists")]
    Project(ProjectKey),
    /// A repository maps to one project.
    #[error("repository already mapped to project {0}")]
    Repository(ProjectKey),
    /// A task outside the file's projects.
    #[error("missing project {0}")]
    MissingProject(ProjectKey),
    /// A repeated task id.
    #[error("duplicate task {0}")]
    Repeated(TaskId),
    /// The next create could reuse this number.
    #[error("project next_number must be greater than the number of {0}")]
    Number(TaskId),
    /// A missing task in an imported project, or a note without its task.
    #[error("missing task {0}")]
    Missing(TaskId),
    /// A duplicate needs its original, possibly in a project to be imported later.
    #[error("closed duplicate {0} lacks a duplicates link")]
    Duplicate(TaskId),
    /// A claim must be released before writing the file.
    #[error("task {0} still has a claim")]
    Claim(TaskId),
    /// A link between two tasks outside the file's projects, which no export holds.
    #[error("neither end of the link is in the file's projects")]
    Unrelated,
    /// A commit cannot represent another event at this revision.
    #[error("too many events or revisions for {0}")]
    Exhausted(TaskId),
    /// The normal graph rules also apply to an import.
    #[error(transparent)]
    Graph(Box<StoreError>),
}

impl ImportError {
    /// Attach the source line to a refusal.
    pub fn at(self, line: usize) -> StoreError {
        StoreError::Import { line, source: self }
    }
}

/// What to write after resolving references against both the file and the transaction.
#[derive(Debug, Default)]
pub struct ImportPlan<'a> {
    /// Links between two of the file's tasks, without repeats, their graph rules checked.
    pub links: Vec<(usize, &'a Link)>,
    /// Links to tasks already in the database, each to be added by `link`'s rules.
    pub crossing: Vec<(usize, &'a Link)>,
    /// New tasks whose revisions also change by linking to a previously imported task.
    pub bump: BTreeSet<TaskId>,
    /// Counts and omissions, completed when the links have been written.
    pub result: Imported,
}

impl ImportFile {
    /// Tasks to look up outside the file. A missing task *inside* a file project is
    /// always a broken reference.
    pub fn external(&self) -> BTreeSet<&TaskId> {
        let keys: BTreeSet<_> = self.projects.iter().map(|(_, p)| &p.key).collect();
        self.links
            .iter()
            .flat_map(|(_, l)| [l.from(), l.to()])
            .filter(|id| !keys.contains(&id.project))
            .collect()
    }

    /// Resolve the whole file before relying on any particular line order.
    ///
    /// # Errors
    /// A project, mapping, number or reference that would make the import inconsistent.
    pub fn plan<'a>(
        &'a self,
        existing: &[Project],
        outside: &BTreeSet<TaskId>,
    ) -> StoreResult<ImportPlan<'a>> {
        let mut projects = BTreeMap::new();
        let mut mappings = HashMap::new();
        for p in existing {
            for repo in &p.repos {
                mappings.insert(repo, &p.key);
            }
        }
        for (line, p) in &self.projects {
            if existing.iter().any(|old| old.key == p.key)
                || projects.insert(&p.key, p.next_number).is_some()
            {
                return Err(ImportError::Project(p.key.clone()).at(*line));
            }
            for repo in &p.repos {
                if let Some(owner) = mappings.insert(repo, &p.key) {
                    return Err(ImportError::Repository(owner.clone()).at(*line));
                }
            }
        }
        let mut tasks = BTreeSet::new();
        let duplicates: BTreeSet<_> = self
            .links
            .iter()
            .filter(|(_, l)| l.kind() == LinkKind::Duplicates)
            .map(|(_, l)| l.from())
            .collect();
        for (line, task) in &self.tasks {
            let id = &task.id;
            let Some(next) = projects.get(&id.project) else {
                return Err(ImportError::MissingProject(id.project.clone()).at(*line));
            };
            if id.number >= *next {
                return Err(ImportError::Number(id.clone()).at(*line));
            }
            if !tasks.insert(id) {
                return Err(ImportError::Repeated(id.clone()).at(*line));
            }
            if task.claim().is_some() || task.last_claim().is_some() {
                return Err(ImportError::Claim(id.clone()).at(*line));
            }
            if task
                .state()
                .closure()
                .is_some_and(|c| c.outcome == Outcome::Duplicate)
                && !duplicates.contains(id)
            {
                return Err(ImportError::Duplicate(id.clone()).at(*line));
            }
        }
        for (line, note) in &self.notes {
            if !tasks.contains(&note.task) {
                return Err(ImportError::Missing(note.task.clone()).at(*line));
            }
        }
        let mut plan = ImportPlan::default();
        let mut seen = HashSet::new();
        for (line, link) in &self.links {
            if !seen.insert(link) {
                continue;
            }
            let ends = [link.from(), link.to()];
            if ends.iter().all(|id| !projects.contains_key(&id.project)) {
                return Err(ImportError::Unrelated.at(*line));
            }
            for id in ends {
                if projects.contains_key(&id.project) && !tasks.contains(id) {
                    return Err(ImportError::Missing(id.clone()).at(*line));
                }
            }
            if ends
                .iter()
                .any(|id| !tasks.contains(id) && !outside.contains(*id))
            {
                plan.result.skipped_links.push(link.clone());
                continue;
            }
            if ends.iter().any(|id| outside.contains(*id)) {
                plan.bump
                    .extend(ends.into_iter().filter(|id| tasks.contains(id)).cloned());
                plan.crossing.push((*line, link));
            } else {
                plan.links.push((*line, link));
            }
        }
        check_graph(&plan.links)?;
        Ok(plan)
    }
}

/// `link`'s rules for edges between tasks that nothing else links to yet: one parent, and
/// no `blocks` or `parent_of` cycle. The refusal names the first line that breaks one.
fn check_graph(links: &[(usize, &Link)]) -> StoreResult<()> {
    let mut children = HashSet::new();
    let mut refused = links
        .iter()
        .find(|(_, l)| l.kind() == LinkKind::ParentOf && !children.insert(l.to()))
        .map(|(line, _)| (*line, StoreError::SecondParent));
    for kind in [LinkKind::Blocks, LinkKind::ParentOf] {
        let edges: Vec<_> = links
            .iter()
            .filter(|(_, l)| l.kind() == kind)
            .copied()
            .collect();
        if let Some(line) = closing_line(&edges)
            && refused.as_ref().is_none_or(|(first, _)| line < *first)
        {
            refused = Some((line, StoreError::Cycle));
        }
    }
    refused.map_or(Ok(()), |(line, e)| {
        Err(ImportError::Graph(Box::new(e)).at(line))
    })
}

/// The line of the first edge that closes a cycle: the last of the shortest cyclic prefix.
fn closing_line(edges: &[(usize, &Link)]) -> Option<usize> {
    if !cyclic(edges) {
        return None;
    }
    let (mut without, mut with) = (0, edges.len());
    while with - without > 1 {
        let middle = usize::midpoint(without, with);
        if cyclic(&edges[..middle]) {
            with = middle;
        } else {
            without = middle;
        }
    }
    Some(edges[with - 1].0)
}

/// Whether the edges hold a cycle: take away each task with nothing left pointing at it,
/// and its edges, until none is left to take. A cycle's edges stay.
fn cyclic(edges: &[(usize, &Link)]) -> bool {
    let mut into: HashMap<&TaskId, usize> = HashMap::new();
    let mut from: HashMap<&TaskId, Vec<&TaskId>> = HashMap::new();
    for (_, link) in edges {
        into.entry(link.from()).or_default();
        *into.entry(link.to()).or_default() += 1;
        from.entry(link.from()).or_default().push(link.to());
    }
    let mut free: Vec<&TaskId> = into
        .iter()
        .filter(|(_, n)| **n == 0)
        .map(|(id, _)| *id)
        .collect();
    let mut taken = 0;
    while let Some(id) = free.pop() {
        for next in from.get(id).into_iter().flatten() {
            taken += 1;
            if let Some(n) = into.get_mut(next) {
                *n -= 1;
                if *n == 0 {
                    free.push(next);
                }
            }
        }
    }
    taken < edges.len()
}

const ROWS: Param = Param::new("rows");
const BATCH: usize = 256;

/// All transaction-dependent checks run again on a retry. Bulk inserts keep round
/// trips proportional to pages, not tasks. They still run every schema guard.
pub(crate) async fn apply(
    tx: &Tx,
    ctx: &WriteContext,
    file: &ImportFile,
) -> Result<Imported, Fail> {
    let mut outside = BTreeSet::new();
    for id in file.external() {
        match write::exists(tx, id).await {
            Ok(()) => {
                outside.insert(id.clone());
            }
            Err(Fail::Store(StoreError::NotFound(_))) => (),
            Err(e) => return Err(e),
        }
    }
    let mut plan = file.plan(&projects_in(tx).await?, &outside)?;
    // Two files with a crossing link can each see the other project missing.
    // Even an omitted edge must contend on the graph, so one retries and adds it.
    if !plan.links.is_empty() || !plan.result.skipped_links.is_empty() {
        write::bump_graph(tx).await?;
    }
    create_projects(tx, file).await?;
    let mut history = History::default();
    history.tasks(tx, ctx, file, &plan.bump).await?;
    history.notes(tx, ctx, file).await?;
    history.links(tx, ctx, &plan.links).await?;
    plan.result.links = u32::try_from(plan.links.len()).unwrap_or(u32::MAX);
    let mut commit = write::Commit::imported(ctx, history.revs, history.seqs)?;
    for (line, link) in plan.crossing {
        match write::add_link(tx, &mut commit, link).await {
            Ok(()) => plan.result.links += 1,
            Err(Fail::Store(e @ (StoreError::Cycle | StoreError::SecondParent))) => {
                return Err(ImportError::Graph(Box::new(e)).at(line).into());
            }
            Err(e) => return Err(e),
        }
    }
    // One compact boundary shares this import's commit stamp. Neither background reader
    // needs its quiet events; the keeper can recover every new task by paging its projects.
    let projects: Vec<String> = file
        .projects
        .iter()
        .map(|(_, p)| p.key.to_string())
        .collect();
    tx.run(
        Stmt::new("CREATE background_change SET projects = $projects RETURN NONE")
            .bind(Param::new("projects"), projects),
    )
    .await?;
    Ok(plan.result)
}

async fn create_projects(tx: &Tx, file: &ImportFile) -> Result<(), Fail> {
    if file.projects.iter().any(|(_, p)| !p.repos.is_empty()) {
        tx.run(Stmt::new("UPSERT counter:repos SET n += 1 RETURN NONE"))
            .await?;
    }
    for (_, p) in &file.projects {
        tx.run(Stmt::new("CREATE $project SET name = $name, repos = $repos, next_number = $number RETURN NONE")
            .bind(Param::new("project"), project_record(&p.key))
            .bind(Param::new("name"), p.name.as_str().to_owned())
            .bind(Param::new("repos"), wire(&p.repos)?)
            .bind(Param::new("number"), i64::from(p.next_number.get()))).await?;
    }
    Ok(())
}

#[derive(Default)]
struct History {
    revs: BTreeMap<TaskId, u32>,
    seqs: BTreeMap<TaskId, u16>,
}

impl History {
    /// The task's next place among this commit's events about it.
    fn place(&mut self, id: &TaskId, line: usize) -> Result<u16, Fail> {
        let next = self.seqs.entry(id.clone()).or_insert(0);
        let seq = *next;
        *next = seq
            .checked_add(1)
            .ok_or_else(|| ImportError::Exhausted(id.clone()).at(line))?;
        Ok(seq)
    }

    async fn tasks(
        &mut self,
        tx: &Tx,
        ctx: &WriteContext,
        file: &ImportFile,
        bump: &BTreeSet<TaskId>,
    ) -> Result<(), Fail> {
        for batch in file.tasks.chunks(BATCH) {
            let mut rows = Vec::new();
            let mut events = Vec::new();
            for (line, task) in batch {
                let rev = if bump.contains(&task.id) {
                    task.rev
                        .next()
                        .ok_or_else(|| ImportError::Exhausted(task.id.clone()).at(*line))?
                } else {
                    task.rev
                }
                .get();
                self.revs.insert(task.id.clone(), rev);
                self.seqs.insert(task.id.clone(), 1_u16);
                rows.push(task_row(task, rev)?);
                events.push(event(
                    ctx,
                    &task.id,
                    rev,
                    0,
                    EventVerb::Created,
                    json!({
                        "status":task.status(), "claim_epoch":task.claim_epoch()
                    }),
                )?);
            }
            tx.wrote_feed();
            tx.run(Stmt::new("INSERT INTO task $rows RETURN NONE").bind(ROWS, rows))
                .await?;
            tx.run(Stmt::new("INSERT INTO event $rows RETURN NONE").bind(ROWS, events))
                .await?;
        }
        Ok(())
    }

    async fn notes(&mut self, tx: &Tx, ctx: &WriteContext, file: &ImportFile) -> Result<(), Fail> {
        for batch in file.notes.chunks(BATCH) {
            let mut rows = Vec::new();
            let mut events = Vec::new();
            for (line, note) in batch {
                let rev = self.revs[&note.task];
                let seq = self.place(&note.task, *line)?;
                let mut row = Object::new();
                row.insert("task", task_record(&note.task));
                row.insert("author", note.author.to_string());
                row.insert("kind", wire(&note.kind)?);
                row.insert("body", note.body.clone());
                row.insert("created_at", to_datetime(note.created_at)?);
                row.insert("task_rev", rev);
                row.insert("task_seq", seq);
                rows.push(row);
                events.push(event(
                    ctx,
                    &note.task,
                    rev,
                    seq,
                    EventVerb::NoteAdded,
                    json!({
                        "kind":note.kind, "author":note.author
                    }),
                )?);
            }
            tx.run(Stmt::new("INSERT INTO note $rows RETURN NONE").bind(ROWS, rows))
                .await?;
            tx.run(Stmt::new("INSERT INTO event $rows RETURN NONE").bind(ROWS, events))
                .await?;
        }
        Ok(())
    }

    /// The edges between the file's tasks, in pages: the plan checked their rules, and
    /// one `link` at a time a project's 10,000 edges outlast the deadline.
    async fn links(
        &mut self,
        tx: &Tx,
        ctx: &WriteContext,
        links: &[(usize, &Link)],
    ) -> Result<(), Fail> {
        for batch in links.chunks(BATCH) {
            for kind in [
                LinkKind::Blocks,
                LinkKind::ParentOf,
                LinkKind::RelatesTo,
                LinkKind::Duplicates,
            ] {
                let edges: Vec<_> = batch
                    .iter()
                    .filter(|(_, l)| l.kind() == kind)
                    .map(|(_, l)| *l)
                    .collect();
                write::relate_all(tx, kind, &edges).await?;
            }
            let mut events = Vec::new();
            for (line, link) in batch {
                for id in [link.from(), link.to()] {
                    let seq = self.place(id, *line)?;
                    events.push(event(
                        ctx,
                        id,
                        self.revs[id],
                        seq,
                        EventVerb::Linked,
                        write::link_json(link),
                    )?);
                }
            }
            tx.run(Stmt::new("INSERT INTO event $rows RETURN NONE").bind(ROWS, events))
                .await?;
        }
        Ok(())
    }
}

fn event(
    ctx: &WriteContext,
    id: &TaskId,
    rev: u32,
    seq: u16,
    verb: EventVerb,
    mut after: serde_json::Value,
) -> Result<Object, Fail> {
    let mut row = Object::new();
    row.insert("task", task_record(id));
    row.insert("task_rev", rev);
    row.insert("task_seq", seq);
    row.insert("actor", ctx.agent.to_string());
    row.insert("machine", ctx.agent.machine().to_string());
    row.insert("verb", verb.as_str().to_owned());
    row.insert("at", to_datetime(ctx.now)?);
    after["imported"] = true.into();
    row.insert("after", after);
    Ok(row)
}

/// Keep the database's record and datetime types. The schema supplies both task clocks.
fn task_row(task: &Task, rev: u32) -> Result<Object, Fail> {
    let Value::Object(mut row) = wire(task)?.into_value() else {
        unreachable!("a task is an object")
    };
    row.remove("created_at");
    row.remove("updated_at");
    row.insert("id", task_record(&task.id));
    row.insert("project", project_record(&task.id.project));
    row.insert("rev", rev);
    if let Some(at) = task.defer_until {
        row.insert("defer_until", to_datetime(at)?);
    }
    if let Some(blocked) = task.state().blocked() {
        let mut b = Object::new();
        b.insert("on", wire(&blocked.on)?);
        b.insert("reason", blocked.reason.clone());
        b.insert("since", to_datetime(blocked.since)?);
        row.insert("blocked", b);
    }
    Ok(row)
}

#[cfg(test)]
#[path = "import_tests.rs"]
mod tests;
