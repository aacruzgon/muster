//! A task's procedure run and its decisions, as the screens show them (docs/procedures.md,
//! "The UI"): the step a run is at and whether anybody but its holder is waited on, what is
//! asked of you, the evidence ladder drawn from the run, and the board of a project's runs by
//! step.
//!
//! Nothing here decides a gate: `musterd` has, and a run records what it decided. The order of
//! the steps and what each waits for are in the definition that the run pinned, which never
//! changes, so each is read once ([`Snapshot::procedures`]). Without it the steps that the run
//! has passed and the one it is at are still known, and the screens say that the others aren't.

use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use muster_api::{
    DecisionView, DefinitionView, EvidenceView, Growing, ProcedureView, RunView, StepView, TaskView,
};
use muster_core::{
    AgentId, BlockedOn, DecisionAddressee, EvidenceValue, ProjectKey, RunEnd, Status, StepKind,
    TaskId,
};

use crate::graphic::Rung;
use crate::markdown;
use crate::model::{Display, Model, short};
use crate::provenance::Source;
use crate::snapshot::{Answer, Snapshot};
use crate::theme::Ink;
use crate::words::counted;

/// How many characters of a head are shown.
const HEAD: usize = 7;

/// The run `task` follows, while it is live.
pub fn live(task: &TaskView) -> Option<&RunView> {
    let closed = task.status.known() == Some(&Status::Closed);
    task.procedure
        .as_ref()
        .filter(|run| run.ended.is_none() && !closed)
}

/// Where a run is: its step, the round it is in, and since when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct At {
    /// The step.
    pub step: String,
    /// The round: 2 the second time the run entered it.
    pub round: u32,
    /// When it entered it.
    pub since: Timestamp,
}

impl At {
    fn of(run: &RunView) -> Self {
        Self {
            step: run.step.clone(),
            round: run.round,
            since: run.since,
        }
    }

    /// `audit 2`: the step and its round.
    pub fn badge(&self) -> String {
        format!("{} {}", self.step, self.round)
    }

    /// [`At::badge`] in at most `room` cells: the step's name is cut, never its round.
    pub fn badge_in(&self, room: u16) -> String {
        let round = format!(" {}", self.round);
        let taken = u16::try_from(round.len()).unwrap_or(u16::MAX);
        let step = crate::canvas::fit(&self.step, room.saturating_sub(taken));
        format!("{step}{round}")
    }

    /// `waiting at audit 2`, or the longest shorter wording that fits `room` cells.
    pub fn waiting_in(&self, room: usize) -> String {
        let badge = self.badge();
        let all = [format!("waiting at {badge}"), format!("at {badge}"), badge];
        let last = all[2].clone();
        all.into_iter()
            .find(|words| crate::canvas::width(words) <= room)
            .unwrap_or(last)
    }
}

/// Where `task`'s live run is.
pub fn at(task: &TaskView) -> Option<At> {
    live(task).map(At::of)
}

/// The steps of `definition`, in the order passes follow.
fn path(definition: &DefinitionView) -> Vec<&StepView> {
    let mut out: Vec<&StepView> = Vec::with_capacity(definition.step.len());
    let mut next = definition.step.first();
    while let Some(step) = next {
        // The server refuses a definition whose passes go round; never loop on one anyway.
        if out.iter().any(|s| s.name == step.name) {
            break;
        }
        out.push(step);
        next = step
            .next
            .as_ref()
            .and_then(|name| definition.step.iter().find(|s| s.name == *name));
    }
    out
}

/// What the step that `task`'s live run is at waits for; none with no live run, or when its
/// definition isn't read.
fn kind_at<'a>(s: &'a Snapshot, task: &TaskView) -> Option<&'a Growing<StepKind>> {
    let run = live(task)?;
    let definition = s.definition(&task.id.project, &run.name, run.version)?;
    let step = definition.step.iter().find(|step| step.name == run.step)?;
    Some(&step.kind)
}

/// Where `task`'s run waits, when that is for something other than the task's own work: CI, an
/// audit, an answer, a merge. `musterd` lists no such task as ready, whatever blocks it or not
/// (docs/procedures.md, "Readiness"). None when the definition isn't read, since the run may
/// then be at its work.
pub fn gate(s: &Snapshot, task: &TaskView) -> Option<At> {
    let kind = kind_at(s, task)?;
    (*kind != StepKind::Work).then(|| at(task)).flatten()
}

/// The questions on `task` that wait on you, the oldest first.
pub fn asked_of_you(task: &TaskView) -> impl Iterator<Item = &DecisionView> {
    open(task).filter(|d| d.to == DecisionAddressee::Person)
}

/// The questions on `task` that nobody has answered.
fn open(task: &TaskView) -> impl Iterator<Item = &DecisionView> {
    task.decisions.iter().filter(|d| d.answer.is_none())
}

/// Whether `task` is blocked on a person.
pub fn blocked_on_you(task: &TaskView) -> bool {
    task.status == Status::Blocked
        && task
            .blocked
            .as_ref()
            .is_some_and(|b| b.on == BlockedOn::Person)
}

/// Whether anything of `task` waits on you: it is blocked on a person, or has a question for
/// you, wherever its run is.
pub fn needs_you(task: &TaskView) -> bool {
    blocked_on_you(task) || asked_of_you(task).next().is_some()
}

/// Whether `task`'s run waits at a `decision` step for your answer.
pub fn held_by_you(s: &Snapshot, task: &TaskView) -> bool {
    kind_at(s, task).is_some_and(|kind| *kind == StepKind::Decision)
        && asked_of_you(task).next().is_some()
}

/// The `decision` step at which `task`'s run waits for your answer, if it is at one.
pub fn asks_at(s: &Snapshot, task: &TaskView) -> Option<At> {
    held_by_you(s, task).then(|| at(task)).flatten()
}

/// The questions that wait on each agent, by the task they are on, in id order.
pub fn asked_of_agents(tasks: &[TaskView]) -> BTreeMap<AgentId, Vec<TaskId>> {
    let mut out: BTreeMap<AgentId, Vec<TaskId>> = BTreeMap::new();
    for task in tasks {
        for question in open(task) {
            if let DecisionAddressee::Agent(agent) = &question.to {
                out.entry(agent.clone()).or_default().push(task.id.clone());
            }
        }
    }
    for tasks in out.values_mut() {
        tasks.sort();
    }
    out
}

/// The task whose run awaits `task`: none for an ordinary task, and for one of a round that is
/// void.
pub fn serves<'a>(
    task: &'a TaskView,
    get: impl Fn(&TaskId) -> Option<&'a TaskView>,
) -> Option<&'a TaskId> {
    let serves = task.serves.as_ref()?;
    let run = live(get(&serves.task)?)?;
    let awaited = run.awaits.as_ref() == Some(&task.id)
        && run.step == serves.step
        && run.round == serves.round;
    awaited.then_some(&serves.task)
}

/// The first characters of a head.
pub fn short_head(head: &str) -> &str {
    head.get(..HEAD).unwrap_or(head)
}

/// Evidence in words but for the head: `pr 72 · branch agent/k12`.
fn fields_words(fields: &BTreeMap<String, EvidenceValue>, head: Option<&str>) -> String {
    let words = |(name, value): (&String, &EvidenceValue)| match value {
        EvidenceValue::Int(n) => format!("{name} {n}"),
        EvidenceValue::Text(text) if is_sha(text) => format!("{name} {}", short_head(text)),
        EvidenceValue::Text(text) => format!("{name} {}", markdown::flat(text)),
    };
    fields
        .iter()
        .filter(|(name, _)| Some(name.as_str()) != head)
        .map(words)
        .collect::<Vec<_>>()
        .join(" · ")
}

fn is_sha(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// One rung of the ladder: a step of the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRung {
    /// The step.
    pub name: String,
    /// The round it is in, or was last; 0 for one the run never entered.
    pub round: u32,
    /// How it stands.
    pub rung: Rung,
    /// Who says that it passed: `musterd`, which decided the gate itself, or whoever reported
    /// an outside fact. None before it passes.
    pub source: Option<Source>,
    /// That in words, or what the step waits for: `enforced · mac:pr72's verdict`,
    /// `reported by mac:orch`, `waits on mus-101`. Empty for a step not reached.
    pub said: String,
    /// When it passed.
    pub at: Option<Timestamp>,
    /// The head it passed for, as it is shown.
    pub head: Option<String>,
    /// Its other evidence, in words.
    pub fields: String,
}

/// The evidence ladder of a task that follows a procedure: its run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ladder {
    /// `pr v3`.
    pub procedure: String,
    /// A rung a step, in the order passes follow.
    pub steps: Vec<StepRung>,
    /// What the run says of itself, and its ink: where it is, that it is done, or how it broke.
    pub verdict: String,
    /// The verdict's ink.
    pub ink: Ink,
    /// The earlier rounds, which the ladder folds: `ci 1, audit 1`; empty with none.
    pub folded: String,
    /// Whether its definition was read: without it the steps not reached aren't known.
    pub known: bool,
}

impl Ladder {
    /// The ladder of `task`; none when it never followed a procedure.
    pub fn of(m: &Model<'_>, task: &TaskView) -> Option<Self> {
        let run = task.procedure.as_ref()?;
        let definition = m
            .snapshot
            .definition(&task.id.project, &run.name, run.version);
        let head_field = definition.and_then(|d| d.head.as_deref()).unwrap_or("head");
        let steps: Vec<StepRung> = steps(definition, run)
            .into_iter()
            .map(|(name, kind)| rung(m, task, run, &name, kind, head_field))
            .collect();
        let (verdict, ink) = verdict(m, task, run, &steps, head_field);
        let folded: Vec<String> = steps
            .iter()
            .filter_map(|step| {
                let entered = run.rounds.get(&step.name).copied().unwrap_or(0);
                // The round a step is in, or passed in, is on its rung; one the run was sent
                // back past has only earlier ones.
                let shown = u32::from(step.rung != Rung::Todo || step.name == run.step);
                let earlier = entered.saturating_sub(shown);
                (earlier > 0).then(|| format!("{} {earlier}", step.name))
            })
            .collect();
        Some(Self {
            procedure: format!("{} v{}", run.name, run.version),
            steps,
            verdict,
            ink,
            folded: folded.join(", "),
            known: definition.is_some(),
        })
    }

    /// Its rungs.
    pub fn rungs(&self) -> Vec<Rung> {
        self.steps.iter().map(|s| s.rung).collect()
    }
}

/// The rungs of `task`'s run, for a strip; none when it follows no live run.
pub fn rungs(m: &Model<'_>, task: &TaskView) -> Option<Vec<Rung>> {
    live(task)?;
    Some(Ladder::of(m, task)?.rungs())
}

type Kind<'a> = Option<&'a Growing<StepKind>>;

/// The run's steps and what each waits for: the definition's, or without it those with a pass,
/// the earliest first, and the one it is at.
fn steps<'a>(definition: Option<&'a DefinitionView>, run: &RunView) -> Vec<(String, Kind<'a>)> {
    if let Some(definition) = definition {
        return path(definition)
            .into_iter()
            .map(|step| (step.name.clone(), Some(&step.kind)))
            .collect();
    }
    let mut passed: Vec<(&String, &EvidenceView)> = run.evidence.iter().collect();
    passed.sort_by_key(|(_, evidence)| evidence.at);
    let mut out: Vec<String> = passed.into_iter().map(|(name, _)| name.clone()).collect();
    if !out.contains(&run.step) {
        out.push(run.step.clone());
    }
    out.into_iter().map(|name| (name, None)).collect()
}

fn text_field<'a>(evidence: &'a EvidenceView, field: &str) -> Option<&'a str> {
    match evidence.fields.get(field)? {
        EvidenceValue::Text(text) => Some(text),
        EvidenceValue::Int(_) => None,
    }
}

/// The step whose report broke the run, and the report: the last accepted, since a breach ends it.
fn breach(run: &RunView) -> Option<(&String, &EvidenceView)> {
    if run.ended != Some(Growing::Known(RunEnd::Breached)) {
        return None;
    }
    run.evidence.iter().max_by_key(|(_, evidence)| evidence.at)
}

fn breached(run: &RunView) -> Option<&String> {
    breach(run).map(|(step, _)| step)
}

/// When a report broke `task`'s run, if one did.
pub fn breached_at(task: &TaskView) -> Option<Timestamp> {
    let (_, evidence) = breach(task.procedure.as_ref()?)?;
    Some(evidence.at)
}

fn rung(
    m: &Model<'_>,
    task: &TaskView,
    run: &RunView,
    name: &str,
    kind: Kind<'_>,
    head_field: &str,
) -> StepRung {
    let round = run.rounds.get(name).copied().unwrap_or(0);
    let mut out = StepRung {
        name: name.to_owned(),
        round,
        rung: Rung::Todo,
        source: None,
        said: String::new(),
        at: None,
        head: None,
        fields: String::new(),
    };
    // A step the run is sent back past loses its evidence, so what there is stands.
    if let Some(evidence) = run.evidence.get(name) {
        let kind = kind.and_then(Growing::known);
        (out.source, out.said) = match kind {
            Some(StepKind::Task) => (
                Some(Source::Muster),
                format!("enforced · {}'s verdict", evidence.by),
            ),
            Some(StepKind::Decision) => (
                Some(Source::Muster),
                "enforced · no question open".to_owned(),
            ),
            _ => (
                Some(Source::Recorded),
                format!("reported by {}", evidence.by),
            ),
        };
        out.rung = if breached(run).is_some_and(|step| step == name) {
            Rung::Breached
        } else {
            Rung::Done
        };
        out.at = Some(evidence.at);
        out.head = text_field(evidence, head_field).map(|head| short_head(head).to_owned());
        out.fields = fields_words(&evidence.fields, Some(head_field));
    } else if run.step == name && live(task).is_some() {
        out.rung = if held_by_you(m.snapshot, task) {
            Rung::Paused
        } else {
            Rung::Current
        };
        out.said = waits_for(m, task, run, kind);
    }
    out
}

/// What the step that a live run is at waits for.
fn waits_for(m: &Model<'_>, task: &TaskView, run: &RunView, kind: Kind<'_>) -> String {
    match kind.and_then(Growing::known) {
        Some(StepKind::Work) => task.claim.as_ref().map_or_else(
            || "nobody holds it".to_owned(),
            |claim| format!("with {}", claim.agent),
        ),
        Some(StepKind::Task) => {
            let Some(id) = &run.awaits else {
                return "waits for its task".to_owned();
            };
            let awaited = m.snapshot.tasks.iter().find(|t| t.id == *id);
            let who = awaited.map(|t| match &t.claim {
                Some(claim) => format!(" · {}", claim.agent),
                None => format!(" · {}", m.display_of(t).name()),
            });
            format!("waits on {id}{}", who.unwrap_or_default())
        }
        Some(StepKind::Decision) => {
            let you = asked_of_you(task).count();
            let others: BTreeSet<String> = open(task)
                .filter_map(|d| match &d.to {
                    DecisionAddressee::Agent(agent) => Some(agent.to_string()),
                    DecisionAddressee::Person => None,
                })
                .collect();
            let others = others.into_iter().collect::<Vec<_>>().join(", ");
            match (you, others.is_empty()) {
                (0, true) => "waits for an answer".to_owned(),
                (0, false) => format!("waits on {others}"),
                (_, true) => format!("on you: {}", counted(you, "question")),
                (_, false) => format!("on you: {}, and {others}", counted(you, "question")),
            }
        }
        Some(StepKind::Check | StepKind::Record) => "waits for a report".to_owned(),
        _ => "the run is here".to_owned(),
    }
}

/// What the run says of itself: `musterd`'s verdict, never one worked out here.
fn verdict(
    m: &Model<'_>,
    task: &TaskView,
    run: &RunView,
    steps: &[StepRung],
    head_field: &str,
) -> (String, Ink) {
    let head = run
        .head
        .as_deref()
        .map_or_else(String::new, |head| format!(" · head {}", short_head(head)));
    let badge = At::of(run).badge();
    match &run.ended {
        None if live(task).is_some() => {
            let passed = steps.iter().filter(|s| s.rung == Rung::Done).count();
            let ink = if held_by_you(m.snapshot, task) {
                Ink::You
            } else {
                Ink::Fg2
            };
            let since = m.ago(run.since);
            (
                format!("at {badge} for {since}{head} · {passed} passed"),
                ink,
            )
        }
        None => (
            format!("the task closed with its run at {badge}"),
            Ink::Warn,
        ),
        Some(Growing::Known(RunEnd::Done)) => (format!("every gate passed{head}"), Ink::Fg2),
        Some(Growing::Known(RunEnd::Breached)) => {
            let at = breached(run);
            let reported = at
                .and_then(|name| run.evidence.get(name))
                .and_then(|evidence| text_field(evidence, head_field));
            let step = at.map_or("a step", String::as_str);
            let why = match (reported, run.head.as_deref()) {
                (Some(got), Some(want)) if got != want => format!(
                    "{step} was of head {}, and the run's is {}",
                    short_head(got),
                    short_head(want)
                ),
                _ => format!("{step} was reported while the run was at {badge}"),
            };
            (format!("✕ breached: {why}"), Ink::Alarm)
        }
        Some(Growing::Known(RunEnd::Detached)) => (
            format!("▲ detached at {badge}: no gate was enforced after it"),
            Ink::Warn,
        ),
        Some(Growing::Known(RunEnd::Abandoned)) => (
            format!("abandoned at {badge}: the task was closed"),
            Ink::Fg2,
        ),
        Some(other) => (
            format!("ended at {badge}: {other_end}", other_end = end_word(other)),
            Ink::Warn,
        ),
    }
}

/// How a run ended, as the API spells it.
fn end_word(end: &Growing<RunEnd>) -> String {
    serde_json::to_value(end)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// A task that a step of a run created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Served {
    /// The task.
    pub task: TaskId,
    /// The step, and the round it was created for.
    pub step: String,
    /// The round.
    pub round: u32,
    /// Its display status.
    pub display: Display,
    /// How it closed, when it did.
    pub outcome: Option<String>,
    /// Its holder, or the last one.
    pub holder: Option<AgentId>,
    /// Its last change.
    pub at: Timestamp,
}

/// The tasks that the steps of `id`'s run created, each round's, the first first.
pub fn served(m: &Model<'_>, id: &TaskId) -> Vec<Served> {
    let mut out: Vec<Served> = m
        .snapshot
        .tasks
        .iter()
        .filter_map(|t| {
            let serves = t.serves.as_ref().filter(|s| s.task == *id)?;
            Some(Served {
                task: t.id.clone(),
                step: serves.step.clone(),
                round: serves.round,
                display: m.display_of(t),
                outcome: t.outcome.as_ref().map(ToString::to_string),
                holder: crate::focus::holder(t).cloned(),
                at: t.updated_at,
            })
        })
        .collect();
    out.sort_by(|a, b| (&a.at, a.round, &a.task).cmp(&(&b.at, b.round, &b.task)));
    out
}

/// What `task`'s run says of its audit, for a track record: whether a task it created gave the
/// verdict that passed. None when it has no say: the task follows no run, the run was let go of,
/// or it asks for no such task.
pub fn audited(tasks: &[TaskView], task: &TaskView) -> Option<bool> {
    let run = task.procedure.as_ref()?;
    let let_go = matches!(
        run.ended,
        Some(Growing::Known(RunEnd::Detached | RunEnd::Abandoned))
    );
    if let_go {
        return None;
    }
    let mut steps = tasks
        .iter()
        .filter_map(|t| t.serves.as_ref())
        .filter(|s| s.task == task.id)
        .map(|s| &s.step)
        .peekable();
    steps.peek()?;
    Some(steps.any(|step| run.evidence.contains_key(step)))
}

/// A procedure's live runs by the step they are at (docs/procedures.md, "The UI"): where each
/// piece of work stands.
#[derive(Debug, Clone)]
pub struct Board<'a> {
    /// The project.
    pub project: &'a ProjectKey,
    /// The procedure's name.
    pub name: &'a str,
    /// The versions these runs pinned, whose steps are the same.
    pub versions: BTreeSet<u32>,
    /// Whether the definition was read: without it only the steps with a run are here.
    pub known: bool,
    /// A column a step, in the order passes follow.
    pub columns: Vec<Column<'a>>,
}

/// One step's runs.
#[derive(Debug, Clone)]
pub struct Column<'a> {
    /// The step.
    pub step: String,
    /// The tasks whose run is at it, the longest there first.
    pub tasks: Vec<&'a TaskView>,
}

impl Board<'_> {
    /// How many runs it has.
    pub fn runs(&self) -> usize {
        self.columns.iter().map(|c| c.tasks.len()).sum()
    }

    /// `muster · pr v3`.
    pub fn title(&self) -> String {
        let versions: Vec<String> = self.versions.iter().map(|v| format!("v{v}")).collect();
        format!("{} · {} {}", self.project, self.name, versions.join(", "))
    }
}

/// The boards of `s`'s live runs, by project and procedure.
///
/// They are the runs `GET /v1/runs` lists, taken from the tasks of the same poll, which hold
/// each run whole: so a board never disagrees with the rest of the screen, and costs no request.
pub fn boards(s: &Snapshot) -> Vec<Board<'_>> {
    type Key<'a> = (&'a ProjectKey, &'a str, bool, Vec<String>);
    let mut found: BTreeMap<Key<'_>, (BTreeSet<u32>, Vec<&TaskView>)> = BTreeMap::new();
    for task in &s.tasks {
        let Some(run) = live(task) else { continue };
        let definition = s.definition(&task.id.project, &run.name, run.version);
        let steps = definition.map_or_else(Vec::new, |d| {
            path(d).into_iter().map(|step| step.name.clone()).collect()
        });
        let key = (
            &task.id.project,
            run.name.as_str(),
            definition.is_some(),
            steps,
        );
        let (versions, tasks) = found.entry(key).or_default();
        versions.insert(run.version);
        tasks.push(task);
    }
    found
        .into_iter()
        .map(|((project, name, known, steps), (versions, tasks))| {
            let mut columns: Vec<Column<'_>> = steps
                .into_iter()
                .map(|step| Column {
                    step,
                    tasks: Vec::new(),
                })
                .collect();
            for task in tasks {
                let Some(run) = live(task) else { continue };
                if let Some(column) = columns.iter_mut().find(|c| c.step == run.step) {
                    column.tasks.push(task);
                } else {
                    columns.push(Column {
                        step: run.step.clone(),
                        tasks: vec![task],
                    });
                }
            }
            for column in &mut columns {
                column
                    .tasks
                    .sort_by_key(|t| (live(t).map(|run| run.since), &t.id));
            }
            Board {
                project,
                name,
                versions,
                known,
                columns,
            }
        })
        .collect()
}

/// The projects whose procedures the by-step view draws with no run in them: every project
/// while no task follows a live run, else none.
pub fn without_runs(s: &Snapshot) -> Vec<ProjectKey> {
    if s.tasks.iter().any(|t| live(t).is_some()) {
        return Vec::new();
    }
    s.projects.iter().map(|p| p.key.clone()).collect()
}

/// The procedures of each project as last defined; none until they are read.
pub fn defined(s: &Snapshot) -> Option<&[ProcedureView]> {
    match &s.graph {
        Some(Answer::Answered(read)) => read.defined.as_deref(),
        _ => None,
    }
}

/// Why some project's procedures aren't read, or aren't as of now, a line each. They are
/// asked for after the graph, so while none are read its failure is theirs.
pub fn not_defined(s: &Snapshot) -> Vec<String> {
    let all = |why: &str| vec![format!("procedures not read: {why}")];
    match &s.graph {
        Some(Answer::Answered(read)) => match &read.failure {
            Some(why) if read.defined.is_none() && read.defined_failures.is_empty() => all(why),
            _ => read.defined_failures.clone(),
        },
        Some(Answer::Failed(why)) => all(why),
        _ => Vec::new(),
    }
}

/// A board for each of [`defined`], its steps' columns with no run in them.
pub fn empty_boards(s: &Snapshot) -> Vec<Board<'_>> {
    let column = |step: &StepView| Column {
        step: step.name.clone(),
        tasks: Vec::new(),
    };
    defined(s)
        .unwrap_or_default()
        .iter()
        .map(|p| Board {
            project: &p.project,
            name: &p.name,
            versions: BTreeSet::from([p.version]),
            known: true,
            columns: path(&p.definition).into_iter().map(column).collect(),
        })
        .collect()
}

/// Whom or what a live run waits on at its step, in a few words, for a card on the board.
pub fn waits_on(m: &Model<'_>, task: &TaskView) -> String {
    live(task).map_or_else(String::new, |run| {
        waits_for(m, task, run, kind_at(m.snapshot, task))
    })
}

/// How long `task`'s run has been at its step.
pub fn at_for(m: &Model<'_>, at: &At) -> String {
    short(
        m.now
            .duration_since(at.since)
            .max(jiff::SignedDuration::ZERO),
    )
}
