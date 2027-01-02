//! Each project's roadmap (wireframe 13, docs/living-roadmap.md), read with `GET
//! /v1/projects/{key}/roadmap`: the plan of the project shown, whole, and a summary of each
//! other's for the list. `musterd` works a plan out, so nothing about one is decided here: this
//! reads it, keeps it while it stands, and finds in it what the screens ask.
//!
//! A plan stands until something that it is worked out from changes, as far as the poll tells
//! ([`Board`]): a task of its project, one of another project's that it has, or which of those are
//! ready. A lease's renewal is such a change, as it is for the graph ([`crate::frontier`]). When
//! any other task changes, which a summary may count without naming it, a plan is at most
//! [`SETTLED`] old. What changes with the time alone, such as work that grows stale, is at most
//! [`KEPT`] old. The plan of a date doesn't change, so it is read once, unless it was cut. GET
//! requests only.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::time::{Duration, Instant};

use jiff::{SignedDuration, Timestamp};
use muster::client::{Client, ClientError};
use muster_api::{ProjectView, RoadmapNodeView, RoadmapView};
use muster_core::{ExitCode, LinkKind, ProjectKey, Revision, TaskId, TaskKind};
use serde::{Deserialize, Serialize};

use crate::frontier::{FAILED_READS, answered, why};
use crate::model::{Model, ProjectTeam};
use crate::snapshot::{Answer, History, Snapshot, no_route};

/// How long a plan is kept while none of its tasks change.
pub const KEPT: SignedDuration = SignedDuration::from_mins(10);

/// How long one is kept while tasks change that it doesn't name.
pub const SETTLED: SignedDuration = SignedDuration::from_mins(1);

/// Why a plan that may have changed wasn't read, where the server was no longer asked.
const NOT_REACHED: &str = "not asked for, since others couldn't be read";

/// How many plans of a date are kept, the last asked for last.
const PAST: usize = 16;

/// How far back the server keeps a plan: as long as it keeps the events of its tasks
/// (docs/living-roadmap.md, "What the plan looked like on a date").
pub const REACH: SignedDuration = SignedDuration::from_hours(24 * 365);

/// The roadmaps as read.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Roadmaps {
    /// Each project's, by key.
    pub plans: Vec<PlanRead>,
    /// The plans of dates.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub past: Vec<PlanRead>,
}

impl Roadmaps {
    /// Nothing that was read stands any longer: what is wanted next is read, whatever has changed.
    /// It is kept until then, and shown.
    pub fn read_again(&mut self) {
        for read in self.plans.iter_mut().chain(&mut self.past) {
            read.again = true;
        }
    }
}

/// What the poll tells of the tasks, by which a plan that was read still stands or not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Board {
    tasks: Vec<(TaskId, Revision)>,
    /// What the server lists as ready. A blocker that closes makes a task ready without a change
    /// to it.
    ready: BTreeSet<TaskId>,
    /// A mark of all the tasks' revisions, another when any task has another.
    mark: u64,
}

impl Board {
    /// As of the poll that gave `s`.
    pub fn of(s: &Snapshot) -> Self {
        let tasks: Vec<_> = s.tasks.iter().map(|t| (t.id.clone(), t.rev)).collect();
        let mut mark = DefaultHasher::new();
        tasks.hash(&mut mark);
        Self {
            tasks,
            ready: s.ready.iter().cloned().collect(),
            mark: mark.finish(),
        }
    }
}

/// What a project's roadmap is asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Asked {
    /// The list's fields alone, without the plan's nodes.
    Summary,
    /// The plan, with what has changed in it.
    Whole {
        /// Since when.
        since: Timestamp,
        /// Its closed tasks too.
        #[serde(default)]
        closed: bool,
    },
    /// The plan as it was then.
    At(Timestamp),
}

impl Asked {
    /// Whether an answer to this answers `wanted` too.
    fn answers(&self, wanted: &Self) -> bool {
        match (self, wanted) {
            (Self::At(_), _) | (_, Self::At(_)) | (Self::Summary, Self::Whole { .. }) => {
                self == wanted
            }
            (_, Self::Summary) => true,
            (
                Self::Whole { since, closed },
                Self::Whole {
                    since: s,
                    closed: c,
                },
            ) => since == s && closed == c,
        }
    }
}

/// One project's roadmap, as last read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanRead {
    /// The project.
    pub project: ProjectKey,
    /// What it was asked for.
    pub asked: Asked,
    /// When it was last asked for, answered or not.
    pub tried: Timestamp,
    /// When `view` was read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<Timestamp>,
    /// The answer: what an earlier read gave where the last one failed; none when none has come.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<RoadmapView>,
    /// The revision of each task it was worked out from, as far as the list of tasks tells.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub revs: BTreeMap<TaskId, Revision>,
    /// Those of them that were ready.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub ready: BTreeSet<TaskId>,
    /// The mark of the whole board it was read from.
    #[serde(default)]
    pub mark: u64,
    /// It is to be read again whatever has changed ([`Roadmaps::read_again`]).
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub again: bool,
    /// Why the last read failed, when it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// Why the server wouldn't say what has changed, when it wouldn't: the plan is here without.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_changes: Option<String>,
}

/// A project, and what is wanted of its roadmap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Want {
    /// The project.
    pub project: ProjectKey,
    /// What.
    pub asked: Asked,
}

impl Want {
    /// Whether it is the plan of a date, which is kept apart.
    const fn is_past(&self) -> bool {
        matches!(self.asked, Asked::At(_))
    }
}

/// When something wanted is read, among the others: the least first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Turn {
    /// Its last read failed, or wasn't reached for others that did. Of these a summary waits for no
    /// whole plan.
    failed: bool,
    is_summary: bool,
    tried: Option<Timestamp>,
}

impl Turn {
    /// That of `want`, of which `kept` was read before.
    fn of(want: &Want, kept: Option<&PlanRead>) -> Self {
        let failed = kept.is_some_and(|kept| kept.failure.is_some());
        Self {
            failed,
            is_summary: !failed && want.asked == Asked::Summary,
            tried: kept.map(|kept| kept.tried),
        }
    }
}

/// What the Roadmap tab shows, which says what it wants read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shown {
    /// The project whose plan is open.
    pub project: Option<ProjectKey>,
    /// Closed tasks are shown in it.
    pub closed: bool,
    /// The date it is shown as of.
    pub at: Option<Timestamp>,
}

/// From when `project`'s changes are listed: your last look, as the debrief has it
/// ([`History::since`]), or the project's creation when that is later. Where it isn't a look of
/// yours but so long ago, it is the whole hour before, so that it doesn't move with each poll.
pub fn since(s: &Snapshot, project: &ProjectView) -> Timestamp {
    let from = History::since(s.you.as_ref(), s.taken_at);
    let look = s.you.as_ref().and_then(crate::snapshot::ForYou::last_look);
    let from = if look == Some(from) {
        from
    } else {
        let past = from.as_second().rem_euclid(3600);
        Timestamp::from_second(from.as_second() - past).unwrap_or(from)
    };
    from.max(project.created_at)
}

/// What the time `at`, from which the changes of `project`'s plan are listed ([`since`]), is: your
/// last look only when it is that. Nothing where you have looked since that plan was read.
pub fn since_what(s: &Snapshot, project: &ProjectView, at: Timestamp) -> Option<&'static str> {
    let look = s.you.as_ref().and_then(crate::snapshot::ForYou::last_look);
    match look {
        Some(look) if look == at => Some("your last look"),
        _ if project.created_at == at => Some("when the project was created or imported"),
        Some(look) if look < at => Some("30 days back: your last look was before that"),
        Some(_) => None,
        None => Some("a day back: nothing here says when you last looked"),
    }
}

/// What the Roadmap tab wants read: the plan it shows, and of each other project a summary.
pub fn wanted(s: &Snapshot, shown: &Shown) -> Vec<Want> {
    let mut out = Vec::with_capacity(s.projects.len() + 1);
    for p in &s.projects {
        let open = shown.project.as_ref() == Some(&p.key);
        if open && let Some(at) = shown.at {
            out.push(Want {
                project: p.key.clone(),
                asked: Asked::At(at),
            });
        }
        let asked = if open {
            Asked::Whole {
                since: since(s, p),
                closed: shown.closed,
            }
        } else {
            Asked::Summary
        };
        out.push(Want {
            project: p.key.clone(),
            asked,
        });
    }
    // The one on screen first, so that no other holds it up.
    out.sort_by_key(|w| w.asked == Asked::Summary);
    out
}

/// What the graph wants read: the plan of each project that has one, for the order of its bands.
pub fn wanted_by_graph(s: &Snapshot) -> Vec<Want> {
    let planned = s.projects.iter().filter(|p| p.roadmap.is_some());
    planned
        .map(|p| Want {
            project: p.key.clone(),
            asked: Asked::Whole {
                since: since(s, p),
                closed: false,
            },
        })
        .collect()
}

/// Everything there is to read: each project's plan, whole. For a snapshot file, which can't ask
/// for more later.
pub fn wanted_by_file(s: &Snapshot) -> Vec<Want> {
    let whole = |p: &ProjectView| Want {
        project: p.key.clone(),
        asked: Asked::Whole {
            since: since(s, p),
            closed: false,
        },
    };
    s.projects.iter().map(whole).collect()
}

/// Asks `client` for `project`'s roadmap.
///
/// # Errors
/// As [`Client::read`].
pub fn ask(
    client: &Client,
    project: &ProjectKey,
    asked: &Asked,
    changes: bool,
) -> Result<RoadmapView, ClientError> {
    let path = format!("/projects/{project}/roadmap");
    match asked {
        Asked::Summary => client.read(&path, &[("summary", "true")]),
        Asked::At(at) => client.read(&path, &[("at", at.to_string().as_str())]),
        Asked::Whole { since, closed } => {
            let since = since.to_string();
            let mut query = Vec::new();
            if changes {
                query.push(("since", since.as_str()));
            }
            if *closed {
                query.push(("closed", "true"));
            }
            client.read(&path, &query)
        }
    }
}

/// The tasks that `view` is worked out from, its project's and those of others that it has: their
/// revisions, and which are ready.
fn watched(
    project: &ProjectKey,
    view: Option<&RoadmapView>,
    board: &Board,
) -> (BTreeMap<TaskId, Revision>, BTreeSet<TaskId>) {
    let nodes = view.map_or(&[][..], |v| v.nodes.as_slice());
    let foreign: BTreeSet<&TaskId> = nodes
        .iter()
        .map(|n| &n.id)
        .filter(|id| id.project != *project)
        .collect();
    let has = |id: &TaskId| id.project == *project || foreign.contains(id);
    let revs = board.tasks.iter().filter(|(id, _)| has(id));
    let ready = board.ready.iter().filter(|id| has(id));
    (revs.cloned().collect(), ready.cloned().collect())
}

impl PlanRead {
    /// Whether it is what was last read of `want`, or is kept for it.
    fn is_of(&self, want: &Want) -> bool {
        self.project == want.project && (!want.is_past() || self.asked == want.asked)
    }

    /// Whether it is still what the server would answer to `want`.
    fn stands(&self, want: &Want, board: &Board, now: Timestamp) -> bool {
        let Some(at) = self.at.filter(|_| self.failure.is_none() && !self.again) else {
            return false;
        };
        if !self.asked.answers(&want.asked) {
            return false;
        }
        let age = now.duration_since(at);
        if matches!(self.asked, Asked::At(_)) {
            // One that was cut may be whole when it is read again.
            return age < KEPT || !self.view.as_ref().is_some_and(|v| v.truncated);
        }
        let kept_for = if self.mark == board.mark {
            KEPT
        } else {
            SETTLED
        };
        let (revs, ready) = watched(&self.project, self.view.as_ref(), board);
        age < kept_for && revs == self.revs && ready == self.ready
    }

    /// Whether it holds the plan's nodes, not its summary alone.
    pub fn whole(&self) -> Option<&RoadmapView> {
        self.view.as_ref().filter(|_| self.asked != Asked::Summary)
    }
}

/// Reads what is `wanted` with `get`, which is told whether to ask for the changes too, keeping
/// what of `previous` still stands. What the server refuses, or can't work out in time, keeps what
/// was read of it before, with why, and the others are read all the same; with no answer from the
/// server no more is asked for, nor once the failed reads have taken [`FAILED_READS`] by `clock`.
/// Whole plans come before the summaries, and of each the one asked for longest ago first. Those
/// whose last read failed, or wasn't reached, come after all of these, whole or not, and again the
/// one asked for longest ago first. So a plan that takes all that time in every pass holds up no
/// other, and each gets its turn. What was read and isn't wanted now is kept as it is.
///
/// # Errors
/// The read that says that the server has no such route.
pub fn read_with(
    mut get: impl FnMut(&ProjectKey, &Asked, bool) -> Result<RoadmapView, ClientError>,
    board: &Board,
    wanted: &[Want],
    now: Timestamp,
    previous: Option<&Roadmaps>,
    mut clock: impl FnMut() -> Instant,
) -> Result<Roadmaps, ClientError> {
    let mut out = previous.cloned().unwrap_or_default();
    let mut order: Vec<(Turn, &Want)> = wanted
        .iter()
        .map(|want| {
            let list = if want.is_past() {
                &out.past
            } else {
                &out.plans
            };
            let kept = list.iter().find(|r| r.is_of(want));
            (Turn::of(want, kept), want)
        })
        .collect();
    order.sort_by_key(|(turn, _)| *turn);
    let mut answers = true;
    let mut spent = Duration::ZERO;
    for (_, want) in order {
        let list = if want.is_past() {
            &mut out.past
        } else {
            &mut out.plans
        };
        let kept = list.iter().position(|r| r.is_of(want));
        let kept = kept.map(|at| list.remove(at));
        let read = match kept {
            Some(kept) if kept.stands(want, board, now) => kept,
            kept if !answers || spent >= FAILED_READS => match kept {
                // It may be old, so it says so. Any that failed since it was asked for comes after it.
                Some(mut kept) => {
                    kept.failure.get_or_insert_with(|| NOT_REACHED.to_owned());
                    kept
                }
                None => continue,
            },
            kept => {
                let began = clock();
                match get_one(&mut get, want, board, now) {
                    Ok(read) => read,
                    Err(e) if no_route(&e) => return Err(e),
                    Err(e) => {
                        spent = spent.saturating_add(clock().saturating_duration_since(began));
                        answers = answered(&e);
                        failed(kept, want, now, &e)
                    }
                }
            }
        };
        list.push(read);
    }
    let over = out.past.len().saturating_sub(PAST);
    out.past.drain(..over);
    out.plans.sort_by(|a, b| a.project.cmp(&b.project));
    Ok(out)
}

/// Reads `want`: a plan whose changes the server refuses to list is read without them.
fn get_one(
    get: &mut impl FnMut(&ProjectKey, &Asked, bool) -> Result<RoadmapView, ClientError>,
    want: &Want,
    board: &Board,
    now: Timestamp,
) -> Result<PlanRead, ClientError> {
    let mut no_changes = None;
    let view = match get(&want.project, &want.asked, true) {
        Err(e)
            if matches!(want.asked, Asked::Whole { .. })
                && e.exit_code() == ExitCode::BadInput
                && !no_route(&e) =>
        {
            no_changes = Some(why(&e));
            get(&want.project, &want.asked, false)?
        }
        read => read?,
    };
    let (revs, ready) = watched(&want.project, Some(&view), board);
    Ok(PlanRead {
        project: want.project.clone(),
        asked: want.asked.clone(),
        tried: now,
        at: Some(now),
        revs,
        ready,
        mark: board.mark,
        again: false,
        view: Some(view),
        failure: None,
        no_changes,
    })
}

/// What is left of `want` after its read failed: what `kept` has, with why.
fn failed(kept: Option<PlanRead>, want: &Want, now: Timestamp, e: &ClientError) -> PlanRead {
    let empty = || PlanRead {
        project: want.project.clone(),
        asked: want.asked.clone(),
        tried: now,
        at: None,
        view: None,
        revs: BTreeMap::new(),
        ready: BTreeSet::new(),
        mark: 0,
        again: false,
        failure: None,
        no_changes: None,
    };
    PlanRead {
        tried: now,
        failure: Some(why(e)),
        ..kept.unwrap_or_else(empty)
    }
}

/// Reads what is `wanted` from `client` ([`read_with`]). A server too old for it is the answer,
/// not a failure.
pub fn read(
    client: &Client,
    board: &Board,
    wanted: &[Want],
    now: Timestamp,
    previous: Option<&Roadmaps>,
) -> Answer<Roadmaps> {
    let get =
        |project: &ProjectKey, asked: &Asked, changes: bool| ask(client, project, asked, changes);
    Answer::of(read_with(get, board, wanted, now, previous, Instant::now))
}

/// The roadmaps read, when any were asked for and the server has them.
fn all(s: &Snapshot) -> Option<&Roadmaps> {
    match &s.roadmaps {
        Some(Answer::Answered(read)) => Some(read),
        _ => None,
    }
}

/// What was read of `project`'s roadmap.
pub fn plan<'a>(s: &'a Snapshot, project: &ProjectKey) -> Option<&'a PlanRead> {
    all(s)?.plans.iter().find(|r| r.project == *project)
}

/// What was read of it as it was at `at`.
pub fn past<'a>(s: &'a Snapshot, project: &ProjectKey, at: Timestamp) -> Option<&'a PlanRead> {
    let of = |r: &&PlanRead| r.project == *project && r.asked == Asked::At(at);
    all(s)?.past.iter().find(of)
}

/// The place of each phase, epic and task in its project's plan, as far as the plans are read.
pub fn order(s: &Snapshot) -> BTreeMap<&TaskId, usize> {
    let plans = all(s).into_iter().flat_map(|r| &r.plans);
    plans
        .filter_map(PlanRead::whole)
        .flat_map(|view| view.nodes.iter().enumerate())
        .map(|(at, node)| (&node.id, at))
        .collect()
}

/// The projects that have a roadmap.
pub fn planned(s: &Snapshot) -> BTreeSet<&ProjectKey> {
    let rooted = s.projects.iter().filter(|p| p.roadmap.is_some());
    rooted.map(|p| &p.key).collect()
}

/// The task `top`, all that is under it, and what runs made for any of those, by the links and the
/// plans read.
pub fn within<'a>(s: &'a Snapshot, top: &TaskId) -> BTreeSet<&'a TaskId> {
    let Some(top) = s.tasks.iter().map(|t| &t.id).find(|id| *id == top) else {
        return BTreeSet::new();
    };
    let mut under: BTreeMap<&TaskId, Vec<&TaskId>> = BTreeMap::new();
    let mut add = |parent: &'a TaskId, child: &'a TaskId| {
        under.entry(parent).or_default().push(child);
    };
    let graph = match &s.graph {
        Some(Answer::Answered(read)) => Some(read),
        _ => None,
    };
    let projects = graph.into_iter().flat_map(|g| &g.projects);
    let roots = graph.into_iter().flat_map(|g| &g.roots);
    let links = projects
        .flat_map(|p| &p.links)
        .chain(roots.flat_map(|r| &r.links))
        .chain(s.details.iter().flat_map(|d| &d.links));
    for link in links.filter(|l| l.kind.known() == Some(&LinkKind::ParentOf)) {
        add(&link.from, &link.to);
    }
    let plans = all(s).into_iter().flat_map(|r| &r.plans);
    for node in plans.filter_map(PlanRead::whole).flat_map(|v| &v.nodes) {
        if let Some(parent) = &node.parent {
            add(parent, &node.id);
        }
    }
    for task in &s.tasks {
        if let Some(serves) = &task.serves {
            add(&serves.task, &task.id);
        }
    }
    let mut out = BTreeSet::from([top]);
    let mut left = vec![top];
    while let Some(at) = left.pop() {
        for child in under.get(at).into_iter().flatten() {
            if out.insert(child) {
                left.push(child);
            }
        }
    }
    out
}

/// A plan as a tree.
#[derive(Debug, Clone)]
pub struct Tree<'a> {
    /// The plan.
    pub view: &'a RoadmapView,
    nodes: BTreeMap<&'a TaskId, &'a RoadmapNodeView>,
    under: BTreeMap<&'a TaskId, Vec<&'a RoadmapNodeView>>,
}

impl<'a> Tree<'a> {
    /// `view`'s nodes as a tree.
    pub fn of(view: &'a RoadmapView) -> Self {
        let mut under: BTreeMap<&TaskId, Vec<&RoadmapNodeView>> = BTreeMap::new();
        for node in &view.nodes {
            if let Some(parent) = &node.parent {
                under.entry(parent).or_default().push(node);
            }
        }
        Self {
            view,
            nodes: view.nodes.iter().map(|n| (&n.id, n)).collect(),
            under,
        }
    }

    /// The node `id`.
    pub fn get(&self, id: &TaskId) -> Option<&'a RoadmapNodeView> {
        self.nodes.get(id).copied()
    }

    /// What is directly under `id`, in plan order.
    pub fn under(&self, id: &TaskId) -> &[&'a RoadmapNodeView] {
        self.under.get(id).map_or(&[], Vec::as_slice)
    }

    /// What is directly under the root, in order: the phases, and any task put there.
    pub fn top(&self) -> impl Iterator<Item = &'a RoadmapNodeView> {
        self.view.nodes.iter().filter(|n| n.depth == 1)
    }

    /// `node` and what it is under, up to the phase.
    fn up(&self, node: &'a RoadmapNodeView) -> Vec<&'a RoadmapNodeView> {
        let mut out = vec![node];
        let mut at = node;
        // A parent is nearer the root, so this ends whatever the answer holds.
        while let Some(parent) = at.parent.as_ref().and_then(|p| self.get(p))
            && parent.depth < at.depth
        {
            out.push(parent);
            at = parent;
        }
        out
    }

    /// The phase that `id` is, or is under.
    pub fn phase(&self, id: &TaskId) -> Option<&'a RoadmapNodeView> {
        let top = self.up(self.get(id)?).pop();
        top.filter(|n| n.depth == 1 && is_epic(n))
    }

    /// The epic that `id` is, or the nearest it is under.
    pub fn epic(&self, id: &TaskId) -> Option<&'a RoadmapNodeView> {
        self.up(self.get(id)?).into_iter().find(|n| is_epic(n))
    }
}

/// Whether `node` is an epic, a phase among them.
pub fn is_epic(node: &RoadmapNodeView) -> bool {
    node.kind.known() == Some(&TaskKind::Epic)
}

/// One project in the list of roadmaps.
#[derive(Debug, Clone, Copy)]
pub struct Entry<'a> {
    /// The project.
    pub project: &'a ProjectView,
    /// What was read of its roadmap.
    pub read: Option<&'a PlanRead>,
    /// Who works on it, and who answers for it.
    pub team: Option<&'a ProjectTeam>,
}

impl<'a> Entry<'a> {
    /// Its roadmap's fields.
    pub fn view(&self) -> Option<&'a RoadmapView> {
        self.read?.view.as_ref()
    }

    /// Whether it has a roadmap.
    pub fn has_roadmap(&self) -> bool {
        self.view()
            .map_or(self.project.roadmap.is_some(), |v| v.root.is_some())
    }

    /// Whether no worker holds a task of it and nobody live answers for it.
    pub fn paused(&self) -> bool {
        self.team.is_some_and(|t| t.paused)
    }

    /// How many of its tasks are open, epics aside.
    pub fn open(&self, s: &Snapshot) -> usize {
        let count = || {
            let of = s.tasks.iter().filter(|t| t.id.project == self.project.key);
            let open = of.filter(|t| t.status.known() != Some(&muster_core::Status::Closed));
            open.filter(|t| t.kind.known() != Some(&TaskKind::Epic))
                .count()
        };
        self.view().map_or_else(count, |v| v.open as usize)
    }
}

/// Every project: those with somebody working or answering first, then the paused ones, then those
/// with no roadmap, each by key, as `muster roadmap --all` lists them.
pub fn entries<'a>(m: &'a Model<'_>) -> Vec<Entry<'a>> {
    let mut out: Vec<Entry<'a>> = m
        .snapshot
        .projects
        .iter()
        .map(|project| Entry {
            project,
            read: plan(m.snapshot, &project.key),
            team: m.team.projects.iter().find(|t| t.key == project.key),
        })
        .collect();
    out.sort_by_key(|e| (!e.has_roadmap(), e.paused(), &e.project.key));
    out
}
