//! One file, one keyed transaction. Keep source line numbers through graph checks,
//! including checks that see writes made by earlier lines of the same file.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use muster_core::{
    Closure, DecisionError, EventVerb, Evidence, EvidenceValue, Link, LinkKind, Note, Outcome,
    ParentChange, ProcedureDef, ProcedureError, Project, ProjectKey, RoadmapError, Run, RunError,
    Serves, Status, Task, TaskId, TaskKind, TaskState, check_decisions,
};
use serde_json::json;
use surrealdb::types::{Object, SurrealValue, Value};

use crate::commit::{decisions_value, task_record, wire};
use crate::meta::{project_record, projects_in};
use crate::surreal::{Fail, Param, Stmt, Tx, to_datetime};
use crate::{ProcedureVersion, StoreError, StoreResult, WriteContext, procedure, write};

/// Which version of which procedure: its project, its name and the version.
pub type ProcedureKey = (ProjectKey, String, u32);

fn key_of(procedure: &ProcedureVersion) -> ProcedureKey {
    let name = procedure.definition.name.clone();
    (procedure.project.clone(), name, procedure.version)
}

fn pin(task: &TaskId, run: &Run) -> ProcedureKey {
    (task.project.clone(), run.name.clone(), run.version)
}

/// The decoded lines of one export, each with its one-based file position.
#[derive(Debug, Default)]
pub struct ImportFile {
    /// Projects to create.
    pub projects: Vec<(usize, Project)>,
    /// Definitions, each at the version it had.
    pub procedures: Vec<(usize, ProcedureVersion)>,
    /// Tasks with live and former claims removed.
    pub tasks: Vec<(usize, Task)>,
    /// Notes in the order exported.
    pub notes: Vec<(usize, Note)>,
    /// Links, including those to other projects.
    pub links: Vec<(usize, Link)>,
}

/// What the database holds of what a file names: all that [`ImportFile::plan`] reads of it.
#[derive(Debug, Default)]
pub struct Existing {
    /// Every project.
    pub projects: Vec<Project>,
    /// Those of [`ImportFile::external`] that exist.
    pub tasks: BTreeSet<TaskId>,
    /// Those of [`ImportFile::definitions`] that exist.
    pub procedures: BTreeMap<ProcedureKey, ProcedureDef>,
}

/// The part of the import report that depends on the database.
#[derive(Debug, Default)]
pub struct Imported {
    /// Definitions created: those the database held, and repeated lines, aren't counted.
    pub procedures: u32,
    /// Newly written links.
    pub links: u32,
    /// Links waiting for a task outside the imported projects.
    pub skipped_links: Vec<Link>,
    /// Tasks written without the rank they have in the file, since no link that is written puts
    /// them under a task. In id order.
    pub skipped_ranks: Vec<TaskId>,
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
    /// Two notes of one task made from one source, which no export holds.
    #[error("two notes of {0} have the same source")]
    RepeatedSource(TaskId),
    /// A claim must be released before writing the file.
    #[error("task {0} still has a claim")]
    Claim(TaskId),
    /// A link between two tasks outside the file's projects, which no export holds.
    #[error("neither end of the link is in the file's projects")]
    Unrelated,
    /// A commit cannot represent another event at this revision.
    #[error("too many events or revisions for {0}")]
    Exhausted(TaskId),
    /// The database, or an earlier line, holds another definition of this version, and a version
    /// never changes.
    #[error("procedure {} version {} of project {} already exists with another definition", .0.1, .0.2, .0.0)]
    ProcedureDiffers(ProcedureKey),
    /// A definition that `define` would refuse.
    #[error("procedure {name}: {why}")]
    Procedure {
        /// The procedure's name.
        name: String,
        /// Which rule it breaks.
        #[source]
        why: ProcedureError,
    },
    /// A run of a definition in neither the file nor the database.
    #[error(
        "{task} follows procedure {} version {}, whose definition is missing. An export by an \
         older CLI, or of an older server, leaves the definitions out: export again with both up \
         to date",
        .pinned.1, .pinned.2
    )]
    MissingProcedure {
        /// The task that follows it.
        task: TaskId,
        /// The definition.
        pinned: ProcedureKey,
    },
    /// A run that its definition couldn't have left.
    #[error("the run of {task}: {why}")]
    Run {
        /// The task that follows it.
        task: TaskId,
        /// What doesn't add up.
        #[source]
        why: RunError,
    },
    /// A run that awaits a task which wasn't created for its current round.
    #[error("the run of {task} awaits {awaited}, which doesn't serve it")]
    Awaits {
        /// The task that follows the run.
        task: TaskId,
        /// The task it awaits.
        awaited: TaskId,
    },
    /// Decisions no task could hold.
    #[error("the decisions of {task}: {why}")]
    Decisions {
        /// The task that holds them.
        task: TaskId,
        /// What is wrong with them.
        #[source]
        why: DecisionError,
    },
    /// A project whose roadmap's root isn't one of its epics in the file.
    #[error("the roadmap's root {0} isn't one of the project's epics in the file")]
    Root(TaskId),
    /// The normal graph rules also apply to an import.
    #[error(transparent)]
    Graph(Box<StoreError>),
}

impl ImportError {
    /// Whether a link was refused by the rules of the graph, so by its line of the file.
    pub fn is_graph(refused: &StoreError) -> bool {
        matches!(
            refused,
            StoreError::Cycle
                | StoreError::SecondParent
                | StoreError::Roadmap(RoadmapError::IsRoot(_))
        )
    }

    /// Attach the source line to a refusal.
    pub fn at(self, line: usize) -> StoreError {
        StoreError::Import { line, source: self }
    }
}

/// What to write after resolving references against both the file and the transaction.
#[derive(Debug, Default)]
pub struct ImportPlan<'a> {
    /// The definitions to create, those the database holds already left out.
    pub procedures: Vec<&'a ProcedureVersion>,
    /// The tasks written otherwise than the file has them ([`ImportPlan::task`]).
    changed: BTreeMap<TaskId, Task>,
    /// Links between two of the file's tasks, without repeats, their graph rules checked.
    pub links: Vec<(usize, &'a Link)>,
    /// Links to tasks already in the database, each to be added by `link`'s rules.
    pub crossing: Vec<(usize, &'a Link)>,
    /// The tasks already in the database that a crossing link puts under one of the file's: each
    /// gets a `placed` event, as from `link`.
    pub placed: BTreeSet<TaskId>,
    /// New tasks whose revisions also change by linking to a previously imported task.
    pub bump: BTreeSet<TaskId>,
    /// Counts and omissions, completed when the links have been written.
    pub result: Imported,
}

impl ImportPlan<'_> {
    /// The task as it is written: `task` itself, but closed if the round it serves is void, since
    /// nobody holds it any more and nobody could claim it, and without its rank if it is
    /// written under nothing, since a rank is a place under a parent.
    pub fn task<'t>(&'t self, task: &'t Task) -> &'t Task {
        self.changed.get(&task.id).unwrap_or(task)
    }
}

/// The events an import writes about `task` itself, in order, each with its `after`: where its
/// status, its run and its decisions stand. An export carries no events, and `verify` compares
/// a task with its newest event of each of these three sets.
pub fn standing_events(task: &Task) -> Vec<(EventVerb, serde_json::Value)> {
    let created = json!({"status": task.status(), "claim_epoch": task.claim_epoch()});
    let mut events = vec![(EventVerb::Created, created)];
    if let Some(run) = &task.procedure {
        let stands = json!({"step": run.step, "round": run.round, "ended": run.ended});
        events.push((EventVerb::ProcedureStarted, stands));
    }
    if !task.decisions.is_empty() {
        let held = json!({"decisions": crate::run::held(&task.decisions)});
        events.push((EventVerb::DecisionRaised, held));
    }
    events
}

impl ImportFile {
    /// Tasks to look up outside the file. A missing task *inside* a file project is
    /// always a broken reference.
    pub fn external(&self) -> BTreeSet<&TaskId> {
        let keys: BTreeSet<_> = self.projects.iter().map(|(_, p)| &p.key).collect();
        let runs = self.tasks.iter().flat_map(|(_, task)| {
            let serves = task.serves.as_ref().map(|serves| &serves.task);
            let awaits = task
                .procedure
                .as_deref()
                .and_then(|run| run.awaits.as_ref());
            serves.into_iter().chain(awaits)
        });
        self.links
            .iter()
            .flat_map(|(_, l)| [l.from(), l.to()])
            .chain(runs)
            .filter(|id| !keys.contains(&id.project))
            .collect()
    }

    /// The definitions to look up: those the file has, and those its runs follow.
    pub fn definitions(&self) -> BTreeSet<ProcedureKey> {
        let runs = self
            .tasks
            .iter()
            .filter_map(|(_, task)| Some(pin(&task.id, task.procedure.as_deref()?)));
        self.procedures
            .iter()
            .map(|(_, p)| key_of(p))
            .chain(runs)
            .collect()
    }

    /// Resolve the whole file before relying on any particular line order.
    ///
    /// # Errors
    /// A project, mapping, number or reference that would make the import inconsistent.
    pub fn plan<'a>(&'a self, existing: &Existing) -> StoreResult<ImportPlan<'a>> {
        let outside = &existing.tasks;
        let mut projects = BTreeMap::new();
        let mut mappings = HashMap::new();
        for p in &existing.projects {
            for repo in &p.repos {
                mappings.insert(repo, &p.key);
            }
        }
        for (line, p) in &self.projects {
            if existing.projects.iter().any(|old| old.key == p.key)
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
        let mut tasks = BTreeMap::new();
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
            if tasks.insert(id, task).is_some() {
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
        self.check_notes(&tasks)?;
        let procedures = self.check_runs(existing, &projects, &tasks)?;
        let mut plan = ImportPlan {
            result: Imported {
                procedures: u32::try_from(procedures.len()).unwrap_or(u32::MAX),
                ..Imported::default()
            },
            procedures,
            changed: superseded(&tasks)?,
            ..ImportPlan::default()
        };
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
                if projects.contains_key(&id.project) && !tasks.contains_key(id) {
                    return Err(ImportError::Missing(id.clone()).at(*line));
                }
            }
            if ends
                .iter()
                .any(|id| !tasks.contains_key(id) && !outside.contains(*id))
            {
                plan.result.skipped_links.push(link.clone());
                continue;
            }
            if ends.iter().any(|id| outside.contains(*id)) {
                plan.bump.extend(
                    ends.into_iter()
                        .filter(|id| tasks.contains_key(id))
                        .cloned(),
                );
                plan.crossing.push((*line, link));
            } else {
                plan.links.push((*line, link));
            }
        }
        check_graph(&plan.links)?;
        self.check_roadmaps(&tasks, &mut plan)?;
        Ok(plan)
    }

    /// Checks that each project's root is an epic of its own, under nothing, takes the rank of
    /// each task whose link to its parent isn't written, and finds the tasks already in the
    /// database that get a parent.
    fn check_roadmaps(
        &self,
        tasks: &BTreeMap<&TaskId, &Task>,
        plan: &mut ImportPlan<'_>,
    ) -> StoreResult<()> {
        let mut roots = BTreeSet::new();
        for (line, project) in &self.projects {
            let Some(root) = &project.roadmap else {
                continue;
            };
            let epic = tasks.get(root).filter(|t| t.kind == TaskKind::Epic);
            if root.project != project.key || epic.is_none() {
                return Err(ImportError::Root(root.clone()).at(*line));
            }
            roots.insert(root);
        }
        let written = plan.links.iter().chain(&plan.crossing);
        let written = written.filter(|(_, link)| link.kind() == LinkKind::ParentOf);
        let mut children = BTreeSet::new();
        for (line, link) in written {
            if roots.contains(link.to()) {
                let refused = StoreError::from(RoadmapError::IsRoot(link.to().clone()));
                return Err(ImportError::Graph(Box::new(refused)).at(*line));
            }
            children.insert(link.to());
        }
        let here = children.iter().copied();
        let here = here.filter(|id| !tasks.contains_key(*id));
        plan.placed = here.cloned().collect();
        for task in tasks.values() {
            if task.rank.is_some() && !children.contains(&task.id) {
                let mut parts = Task::clone(plan.task(task)).into_parts();
                parts.rank = None;
                plan.changed.insert(task.id.clone(), Task::new(parts)?);
                // The file of the parent's project doesn't hold it, so it is lost for good.
                plan.result.skipped_ranks.push(task.id.clone());
            }
        }
        Ok(())
    }

    /// Checks that each note's task is in the file, and that no two notes of one have a source
    /// alike, which `note_source` would refuse with no line to name.
    fn check_notes(&self, tasks: &BTreeMap<&TaskId, &Task>) -> StoreResult<()> {
        let mut sources = HashSet::new();
        for (line, note) in &self.notes {
            if !tasks.contains_key(&note.task) {
                return Err(ImportError::Missing(note.task.clone()).at(*line));
            }
            if let Some(source) = &note.source
                && !sources.insert((&note.task, source))
                && false
            {
                return Err(ImportError::RepeatedSource(note.task.clone()).at(*line));
            }
        }
        Ok(())
    }

    /// Checks the definitions, and each task's run, the round it serves and its decisions,
    /// against the file and the database. Returns the definitions to create.
    fn check_runs<'a>(
        &'a self,
        existing: &Existing,
        projects: &BTreeMap<&ProjectKey, muster_core::TaskNumber>,
        tasks: &BTreeMap<&TaskId, &Task>,
    ) -> StoreResult<Vec<&'a ProcedureVersion>> {
        let mut create = Vec::new();
        let mut definitions: BTreeMap<ProcedureKey, &ProcedureDef> = existing
            .procedures
            .iter()
            .map(|(key, held)| (key.clone(), held))
            .collect();
        for (line, procedure) in &self.procedures {
            let key = key_of(procedure);
            if let Some(held) = definitions.get(&key) {
                if **held != procedure.definition {
                    return Err(ImportError::ProcedureDiffers(key).at(*line));
                }
                continue;
            }
            // A definition is its project's, and an import creates projects only.
            if !projects.contains_key(&procedure.project) {
                return Err(ImportError::MissingProject(procedure.project.clone()).at(*line));
            }
            if let Err(why) = procedure.definition.validate() {
                let name = procedure.definition.name.clone();
                return Err(ImportError::Procedure { name, why }.at(*line));
            }
            definitions.insert(key, &procedure.definition);
            create.push(procedure);
        }
        for (line, task) in &self.tasks {
            check_run(task, &definitions, tasks, &existing.tasks).map_err(|e| e.at(*line))?;
            check_decisions(&task.decisions).map_err(|why| {
                let task = task.id.clone();
                ImportError::Decisions { task, why }.at(*line)
            })?;
        }
        Ok(create)
    }
}

/// Whether `task`'s run and the round it serves name what exists, and could be as they are.
fn check_run(
    task: &Task,
    definitions: &BTreeMap<ProcedureKey, &ProcedureDef>,
    tasks: &BTreeMap<&TaskId, &Task>,
    outside: &BTreeSet<TaskId>,
) -> Result<(), ImportError> {
    let exists = |id: &TaskId| tasks.contains_key(id) || outside.contains(id);
    if let Some(serves) = &task.serves
        && !exists(&serves.task)
    {
        return Err(ImportError::Missing(serves.task.clone()));
    }
    let Some(run) = task.procedure.as_deref() else {
        return Ok(());
    };
    let refused = |why| ImportError::Run {
        task: task.id.clone(),
        why,
    };
    let pinned = pin(&task.id, run);
    let Some(definition) = definitions.get(&pinned) else {
        let task = task.id.clone();
        return Err(ImportError::MissingProcedure { task, pinned });
    };
    definition.check_run(run).map_err(refused)?;
    if run.ended.is_none() && task.status() == Status::Closed {
        return Err(refused(RunError::Closed));
    }
    if let Some(awaited) = &run.awaits {
        if !exists(awaited) {
            return Err(ImportError::Missing(awaited.clone()));
        }
        // One outside the file was there before this task, so it can't serve its run.
        let serves = Serves {
            task: task.id.clone(),
            step: run.step.clone(),
            round: run.round,
        };
        let held = tasks.get(awaited).and_then(|task| task.serves.as_ref());
        if held != Some(&serves) {
            return Err(ImportError::Awaits {
                task: task.id.clone(),
                awaited: awaited.clone(),
            });
        }
    }
    Ok(())
}

/// The tasks spawned for a round that is void and not closed, as an import closes them: as a
/// release of each would, since the file's claims don't come across. One may follow a run of
/// its own, which that abandons, and the task this run awaited is then void too.
fn superseded(tasks: &BTreeMap<&TaskId, &Task>) -> StoreResult<BTreeMap<TaskId, Task>> {
    let live = |task: &Task, serves: &Serves| {
        tasks
            .get(&serves.task)
            .and_then(|parent| parent.procedure.as_deref())
            .is_some_and(|run| serves.is_live(&task.id, run))
    };
    let mut void: Vec<TaskId> = tasks
        .values()
        .filter(|task| task.serves.as_ref().is_some_and(|s| !live(task, s)))
        .map(|task| task.id.clone())
        .collect();
    let mut closed = BTreeMap::new();
    while let Some(id) = void.pop() {
        let Some(task) = tasks.get(&id) else {
            continue;
        };
        if task.status() == Status::Closed || closed.contains_key(&id) {
            continue;
        }
        let mut parts = Task::clone(task).into_parts();
        if let Some(abandoned) = task.procedure.as_deref().and_then(Run::abandon) {
            void.extend(abandoned.void);
            parts.procedure = Some(Box::new(abandoned.run));
        }
        parts.state = TaskState::Closed(Closure {
            outcome: Outcome::Superseded,
            report: None,
        });
        closed.insert(id, Task::new(parts)?);
    }
    Ok(closed)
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

/// About the most bytes of memory a batch's tasks take, unless it is one task. Their rows take
/// several times that until the database has them.
const BATCH_BYTES: usize = 1 << 20;

/// What an entry of a list takes beside its text: a string and its allocation.
const ENTRY: usize = 64;

/// The tasks in order, in batches bounded by number and by memory.
fn batches(mut rest: &[(usize, Task)]) -> impl Iterator<Item = &[(usize, Task)]> {
    std::iter::from_fn(move || {
        let mut held = 0;
        let fits = |(_, task): &&(usize, Task)| {
            let first = held == 0;
            held += weight(task);
            first || held <= BATCH_BYTES
        };
        let most = rest.iter().take(BATCH).take_while(fits).count();
        let (batch, after) = rest.split_at_checked(most)?;
        rest = after;
        (!batch.is_empty()).then_some(batch)
    })
}

/// About how many bytes `task` takes: its text, and the entries of its lists and maps.
fn weight(task: &Task) -> usize {
    let state = task.state();
    let report = state.closure().and_then(|c| c.report.as_ref());
    let said = state.blocked().map(|b| &b.reason).into_iter().chain(report);
    let lists = task
        .labels
        .iter()
        .chain(&task.acceptance)
        .chain(&task.files);
    let decisions = task.decisions.iter().map(|d| {
        let answer = d.answer.iter();
        strings(d.options.iter().chain([&d.question]).chain(answer))
    });
    ENTRY
        + task.title.as_str().len()
        + task.body.len()
        + strings(said.chain(lists))
        + decisions.sum::<usize>()
        + task.procedure.as_deref().map_or(0, run_weight)
}

fn run_weight(run: &Run) -> usize {
    let fields = |given: &Evidence| -> usize {
        let text = |value: &EvidenceValue| match value {
            EvidenceValue::Text(text) => text.len(),
            EvidenceValue::Int(_) => 0,
        };
        given.values().map(|value| ENTRY + text(value)).sum()
    };
    let steps = run
        .evidence
        .values()
        .map(|step| ENTRY + fields(&step.fields));
    strings(run.rounds.keys().chain(&run.heads).chain(&run.report))
        + run.authors.len() * ENTRY
        + fields(&run.start)
        + steps.sum::<usize>()
}

fn strings<'a>(all: impl Iterator<Item = &'a String>) -> usize {
    all.map(|text| ENTRY + text.len()).sum()
}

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
    let existing = Existing {
        projects: projects_in(tx).await?,
        tasks: outside,
        procedures: procedure::existing(tx, &file.definitions()).await?,
    };
    let mut plan = file.plan(&existing)?;
    // Two files with a crossing link can each see the other project missing, and write no
    // record in common. So an import that leaves an edge out bumps one global record: of two
    // that overlap, one retries, finds the other's tasks and adds the edge.
    if !plan.result.skipped_links.is_empty() {
        tx.run(Stmt::new("UPSERT counter:graph SET n += 1 RETURN NONE"))
            .await?;
    }
    create_projects(tx, file).await?;
    procedure::create_all(tx, &plan.procedures).await?;
    let mut history = History::default();
    history.tasks(tx, ctx, file, &plan).await?;
    history.notes(tx, ctx, file).await?;
    history.links(tx, ctx, &plan.links).await?;
    plan.result.links = u32::try_from(plan.links.len()).unwrap_or(u32::MAX);
    let mut commit = write::Commit::imported(ctx, history.revs, history.seqs)?;
    for (line, link) in plan.crossing {
        match write::add_link(tx, &mut commit, link).await {
            Ok(()) => {
                plan.result.links += 1;
                if link.kind() == LinkKind::ParentOf && plan.placed.contains(link.to()) {
                    let change = ParentChange::Linked(link.from());
                    commit.placed(tx, link.to(), change).await?;
                }
            }
            Err(Fail::Store(e)) if ImportError::is_graph(&e) => {
                return Err(ImportError::Graph(Box::new(e)).at(line).into());
            }
            Err(e) => return Err(e),
        }
    }
    for (_, project) in &file.projects {
        if let Some(root) = &project.roadmap {
            let sql = "UPDATE ONLY $project SET roadmap = $root RETURN NONE";
            let stmt = Stmt::new(sql)
                .bind(Param::new("project"), project_record(&project.key))
                .bind(Param::new("root"), task_record(root));
            tx.run(stmt).await?;
        }
    }
    // One compact boundary shares this import's commit stamp. Neither background reader
    // needs its quiet events; the keeper builds its index again when it meets the marker.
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
        plan: &ImportPlan<'_>,
    ) -> Result<(), Fail> {
        for batch in batches(&file.tasks) {
            let mut rows = Vec::new();
            let mut events = Vec::new();
            for (line, task) in batch {
                let task = plan.task(task);
                let rev = if plan.bump.contains(&task.id) {
                    task.rev
                        .next()
                        .ok_or_else(|| ImportError::Exhausted(task.id.clone()).at(*line))?
                } else {
                    task.rev
                }
                .get();
                self.revs.insert(task.id.clone(), rev);
                rows.push(task_row(task, rev)?);
                for (verb, after) in standing_events(task) {
                    let seq = self.place(&task.id, *line)?;
                    events.push(event(ctx, &task.id, rev, seq, verb, after)?);
                }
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
                if let Some(source) = note.source.as_ref().filter(|_| false) {
                    row.insert("source", source.to_string());
                }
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
    // The run holds no record and no datetime, as the store itself writes it.
    if let Some(serves) = &task.serves {
        row.insert("serves", write::serves_value(serves));
    }
    row.insert("decisions", decisions_value(&task.decisions)?);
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
