//! Agent detail (wireframe 06, "intent, heartbeat, record"): what an agent is trying to
//! do, whether it is healthy, how long it has run without you against a tolerance, and
//! its track record, from what Muster records today.
//!
//! - **Intent** is its task's brief; its **plan** is the newest note it wrote with a
//!   Markdown task list (`- [ ]`, `- [x]`), ticked as it ticked them: its own word.
//! - **Heartbeat**: its claim's last 3 hours, notes as dots, and the lease ring. A renewal
//!   writes no event, so the sawtooth of past renewals isn't known; turns and tokens are
//!   not recorded at all.
//! - **Supervision**: the time since a person (an agent of kind `human`, or named
//!   `human`) last acted on its task, an event or a note, or since the claim began; and
//!   since the first responder (the orchestrator) did. The **tolerance** is the median,
//!   over its record's closed tasks read in full, of each one's longest claimed stretch
//!   without a person's touch: learned from the lane's history, as DESIGN.md P10 asks.
//! - **Track record**: the tasks held (now or last) by agents of its kind and model in its
//!   role, over 30 days ([`crate::focus::record`]): closed done, released, expired, taken
//!   back, and for work, the audits its closes were due: a close that names a pull
//!   request no audit task names is a **missed audit**, counted as a failure.

use jiff::{SignedDuration, Timestamp};
use muster_api::{ActorView, AgentView, Growing, HistoryView, NoteView, TaskView};
use muster_core::{AgentId, AgentKind, EventVerb, Outcome};

use crate::focus::{self, Make, Role, audited_pr};
use crate::markdown;
use crate::metrics::Scrape;
use crate::model::{Model, Yours, pr_named};
use crate::snapshot::Snapshot;

/// How far back the heartbeat looks.
pub const HEARTBEAT: SignedDuration = SignedDuration::from_hours(3);

/// The fewest runs a tolerance is learned from.
pub const TOLERANCE_RUNS: usize = 3;

/// The plan an agent posted: a task list in its newest note that has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// When the note was written.
    pub at: Timestamp,
    /// Each step, and whether it is ticked.
    pub steps: Vec<(String, bool)>,
}

impl Plan {
    /// How many steps are ticked.
    pub fn done(&self) -> usize {
        self.steps.iter().filter(|(_, d)| *d).count()
    }
}

/// How long an agent has run without a person, and without the orchestrator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Touch {
    /// When a person last acted on its task, if one did since the claim began.
    pub human: Option<Timestamp>,
    /// Since then, or since the claim began.
    pub since_human: SignedDuration,
    /// The first responder, when the agents list names one.
    pub orchestrator: Option<AgentId>,
    /// When it last acted on the task, if it did since the claim began.
    pub orchestrated: Option<Timestamp>,
    /// Since then, or since the claim began.
    pub since_orchestrator: SignedDuration,
    /// The tolerance and how many runs it was learned from; none with fewer than
    /// [`TOLERANCE_RUNS`].
    pub tolerance: Option<(SignedDuration, usize)>,
    /// How many runs there were, when too few.
    pub runs: usize,
}

/// The outcomes of an agent's make in its role.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Record {
    /// Tasks held, now or last.
    pub tasks: usize,
    /// Closed done.
    pub done: usize,
    /// Closed otherwise (won't fix, duplicate, superseded).
    pub other: usize,
    /// Still open.
    pub open: usize,
    /// Released by their holder.
    pub released: usize,
    /// Leases that ran out.
    pub expired: usize,
    /// Released by someone else (`--force`): taken back.
    pub taken_back: usize,
    /// Closes done that named a pull request, so were due an audit.
    pub due: usize,
    /// Of those, the ones an audit task names.
    pub audited: usize,
    /// Of those, the ones whose audit closed done.
    pub passed: usize,
    /// The ones no audit task names: missed, a failure.
    pub missed: usize,
    /// The median claim, over the claims read in full that ended.
    pub median_claim: Option<SignedDuration>,
    /// How many tasks of the record were read in full (events and notes).
    pub read: usize,
}

impl Record {
    /// Closes that count as a success: done, less the missed audits.
    pub const fn succeeded(&self) -> usize {
        self.done.saturating_sub(self.missed)
    }
}

/// Agent detail, worked out once per frame.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentDetail {
    /// The agent.
    pub agent: AgentId,
    /// The agents list's entry, when the list holds it.
    pub view: Option<AgentView>,
    /// Its make, when the list says.
    pub make: Option<Make>,
    /// Its role.
    pub role: Role,
    /// The task it holds now (the first in id order), if any.
    pub task: Option<TaskView>,
    /// How many more it holds.
    pub more_claims: usize,
    /// What its brief says it is for, Markdown removed.
    pub intent: String,
    /// Its plan.
    pub plan: Option<Plan>,
    /// Its task's notes, newest first.
    pub notes: Vec<NoteView>,
    /// Supervision, when it holds a claim.
    pub touch: Option<Touch>,
    /// Its track record.
    pub record: Record,
    /// Its unread notices, from `muster_inbox_unread`.
    pub unread: Option<f64>,
    /// Whether its task was read in full.
    pub full: bool,
    /// A full read's failure, in words.
    pub failure: Option<String>,
}

impl AgentDetail {
    /// Agent `agent` as of `m`.
    pub fn new(m: &Model<'_>, agent: &AgentId) -> Self {
        let s = m.snapshot;
        let view = focus::agent_view(s, agent).cloned();
        let claims = focus::claims(s, agent);
        let task = claims.first().map(|t| (*t).clone());
        let full_of = |t: &TaskView| s.dossiers.as_ref().and_then(|d| d.task(&t.id));
        let full = task.as_ref().and_then(full_of);
        let notes: Vec<NoteView> = full.map_or_else(
            || {
                task.as_ref()
                    .and_then(|t| s.details.iter().find(|d| d.task.id == t.id))
                    .and_then(|d| d.notes.clone())
                    .unwrap_or_default()
            },
            |d| d.notes.clone().unwrap_or_default(),
        );
        let events = full.and_then(|d| d.events.clone()).unwrap_or_default();
        let record_tasks = focus::record(s, agent, m.now);
        let group = |a: &AgentId| {
            a == agent
                || view.as_ref().is_some_and(|v| {
                    focus::agent_view(s, a).is_some_and(|o| Make::of(o) == Make::of(v))
                })
        };
        let (record, runs) = record(s, &record_tasks, &group);
        let touch = task
            .as_ref()
            .and_then(|t| t.claim.as_ref())
            .map(|c| touch(m, c.claimed_at, &events, &notes, &runs));
        let mut newest_first = notes.clone();
        newest_first.reverse();
        Self {
            agent: agent.clone(),
            make: view.as_ref().map(Make::of),
            view,
            role: focus::role_of(s, agent),
            intent: task
                .as_ref()
                .map(|t| markdown::plain(&t.body))
                .unwrap_or_default(),
            plan: plan(&notes, agent),
            notes: newest_first,
            more_claims: claims.len().saturating_sub(1),
            touch,
            record,
            unread: unread(s, agent),
            full: full.is_some(),
            failure: s.dossiers.as_ref().and_then(|d| d.failure.clone()),
            task,
        }
    }

    /// The first responder's id, when the agents list names one.
    pub fn orchestrator(m: &Model<'_>) -> Option<AgentId> {
        match &m.crew {
            Yours::Known(c) => c.first_responder.as_ref().map(|r| r.agent.clone()),
            _ => None,
        }
    }
}

/// Whether `agent` is a person: its kind is `human`, or its name is.
fn is_person(s: &Snapshot, agent: &AgentId) -> bool {
    agent.name() == "human"
        || focus::agent_view(s, agent).is_some_and(|v| v.kind == Growing::Known(AgentKind::Human))
}

/// Who made `e`, when an agent did.
fn actor(e: &HistoryView) -> Option<&AgentId> {
    match &e.actor {
        ActorView::Agent(a) => Some(a),
        ActorView::System(_) => None,
    }
}

/// When agents for which `who` holds last acted on the task since `from`: an event they
/// made or a note they wrote.
fn last_touch(
    from: Timestamp,
    events: &[HistoryView],
    notes: &[NoteView],
    who: impl Fn(&AgentId) -> bool,
) -> Option<Timestamp> {
    let by_event = events
        .iter()
        .filter(|e| e.at >= from && actor(e).is_some_and(&who))
        .map(|e| e.at);
    let by_note = notes
        .iter()
        .filter(|n| n.created_at >= from && who(&n.author))
        .map(|n| n.created_at);
    by_event.chain(by_note).max()
}

/// Supervision of a claim that began at `claimed_at`.
fn touch(
    m: &Model<'_>,
    claimed_at: Timestamp,
    events: &[HistoryView],
    notes: &[NoteView],
    runs: &[SignedDuration],
) -> Touch {
    let human = last_touch(claimed_at, events, notes, |a| is_person(m.snapshot, a));
    let orchestrator = AgentDetail::orchestrator(m);
    let orchestrated = orchestrator
        .as_ref()
        .and_then(|o| last_touch(claimed_at, events, notes, |a| a == o));
    let since = |at: Option<Timestamp>| m.now.duration_since(at.unwrap_or(claimed_at));
    Touch {
        since_human: since(human),
        since_orchestrator: since(orchestrated),
        human,
        orchestrator,
        orchestrated,
        tolerance: (runs.len() >= TOLERANCE_RUNS).then(|| (median(runs), runs.len())),
        runs: runs.len(),
    }
}

/// The median of `values`, which isn't empty: the lower middle of an even count.
fn median(values: &[SignedDuration]) -> SignedDuration {
    let mut v = values.to_vec();
    v.sort();
    v.get(v.len().saturating_sub(1) / 2)
        .copied()
        .unwrap_or_default()
}

/// The plan in `notes` (commit order) by `agent`: its newest note with a task list.
fn plan(notes: &[NoteView], agent: &AgentId) -> Option<Plan> {
    notes
        .iter()
        .rev()
        .filter(|n| n.author == *agent)
        .find_map(|n| {
            let steps: Vec<(String, bool)> = n.body.lines().filter_map(task_item).collect();
            (!steps.is_empty()).then(|| Plan {
                at: n.created_at,
                steps,
            })
        })
}

/// A Markdown task list's item: `- [ ] text`, `* [x] text`, its text and whether ticked.
fn task_item(line: &str) -> Option<(String, bool)> {
    let rest = line.trim_start();
    let rest = rest
        .strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))
        .or_else(|| rest.strip_prefix("+ "))?;
    let (done, text) = if let Some(t) = rest.strip_prefix("[ ]") {
        (false, t)
    } else if let Some(t) = rest
        .strip_prefix("[x]")
        .or_else(|| rest.strip_prefix("[X]"))
    {
        (true, t)
    } else {
        return None;
    };
    let text = markdown::flat(text.trim());
    (!text.is_empty()).then_some((text, done))
}

/// The track record over `tasks`, and the runs without a person's touch of those closed
/// and read in full; `group` says which agents are of the make.
fn record(
    s: &Snapshot,
    tasks: &[&TaskView],
    group: &dyn Fn(&AgentId) -> bool,
) -> (Record, Vec<SignedDuration>) {
    let mut r = Record {
        tasks: tasks.len(),
        ..Record::default()
    };
    let mut claims = Vec::new();
    let mut runs = Vec::new();
    for t in tasks {
        let closed = t.outcome.is_some();
        let done = t.outcome == Some(Growing::Known(Outcome::Done));
        match (closed, done) {
            (true, true) => r.done += 1,
            (true, false) => r.other += 1,
            _ => r.open += 1,
        }
        let full = s.dossiers.as_ref().and_then(|d| d.task(&t.id));
        let events = full.and_then(|d| d.events.as_deref()).unwrap_or_default();
        let notes = full.and_then(|d| d.notes.as_deref()).unwrap_or_default();
        if full.is_some() {
            r.read += 1;
        }
        tally(&mut r, events, group);
        let (stretches, held) = stretches(s, events);
        claims.extend(held);
        if closed && let Some(longest) = stretches.into_iter().max() {
            runs.push(longest);
        }
        if done && focus::role(t) == Role::Worker {
            audits(&mut r, s, t, notes);
        }
    }
    r.median_claim = (!claims.is_empty()).then(|| median(&claims));
    (r, runs)
}

/// Counts a task's releases, expiries and take-backs by agents of the group.
fn tally(r: &mut Record, events: &[HistoryView], group: &dyn Fn(&AgentId) -> bool) {
    let mut holder: Option<AgentId> = None;
    for e in events {
        let Some(&verb) = e.verb.known() else {
            continue;
        };
        match verb {
            EventVerb::Claimed | EventVerb::Revived => holder = actor(e).cloned(),
            EventVerb::Expired => {
                if holder.as_ref().is_some_and(group) {
                    r.expired += 1;
                }
                holder = None;
            }
            EventVerb::Released => {
                if let Some(h) = holder.take().filter(|h| group(h)) {
                    if actor(e) == Some(&h) {
                        r.released += 1;
                    } else {
                        r.taken_back += 1;
                    }
                }
            }
            EventVerb::Closed | EventVerb::Blocked => holder = None,
            _ => {}
        }
    }
}

/// A task's claimed stretches without a person's touch, and its claims' lengths: each
/// claim, from its start (or revival) to its end, cut where a person acted.
fn stretches(s: &Snapshot, events: &[HistoryView]) -> (Vec<SignedDuration>, Vec<SignedDuration>) {
    let mut stretches = Vec::new();
    let mut held = Vec::new();
    let mut start: Option<Timestamp> = None;
    let mut claim: Option<Timestamp> = None;
    for e in events {
        let Some(&verb) = e.verb.known() else {
            continue;
        };
        match verb {
            EventVerb::Claimed | EventVerb::Revived => {
                start = Some(e.at);
                claim = claim.or(Some(e.at));
            }
            EventVerb::Expired | EventVerb::Released | EventVerb::Closed | EventVerb::Blocked => {
                if let Some(at) = start.take() {
                    stretches.push(e.at.duration_since(at));
                }
                if let Some(at) = claim.take() {
                    held.push(e.at.duration_since(at));
                }
            }
            _ if actor(e).is_some_and(|a| is_person(s, a)) => {
                if let Some(at) = start.replace(e.at) {
                    stretches.push(e.at.duration_since(at));
                }
            }
            _ => {}
        }
    }
    (stretches, held)
}

/// A close done by work: due an audit when its report (or its notes) names a pull
/// request; audited when an audit task names it; missed when none does.
fn audits(r: &mut Record, s: &Snapshot, t: &TaskView, notes: &[NoteView]) {
    let Some(pr) = t
        .report
        .as_deref()
        .and_then(pr_named)
        .or_else(|| notes.iter().rev().find_map(|n| pr_named(&n.body)))
    else {
        return;
    };
    r.due += 1;
    let audit = s
        .tasks
        .iter()
        .filter(|a| audited_pr(a) == Some(pr))
        .max_by_key(|a| a.updated_at);
    match audit {
        Some(a) => {
            r.audited += 1;
            if a.outcome == Some(Growing::Known(Outcome::Done)) {
                r.passed += 1;
            }
        }
        None => r.missed += 1,
    }
}

/// `agent`'s unread notices from `/metrics` (`muster_inbox_unread`).
fn unread(s: &Snapshot, agent: &AgentId) -> Option<f64> {
    let scrape = Scrape::parse(s.metrics.as_deref()?);
    scrape.sum_by("muster_inbox_unread", "agent", &agent.to_string())
}

#[cfg(test)]
mod tests {
    use super::task_item;

    #[test]
    fn a_plan_is_a_markdown_task_list() {
        assert_eq!(
            task_item("- [x] feed reader with overlap"),
            Some(("feed reader with overlap".to_owned(), true))
        );
        assert_eq!(
            task_item("  * [ ] push adapters: `rex`, webhook"),
            Some(("push adapters: rex, webhook".to_owned(), false))
        );
        assert_eq!(task_item("- plain item"), None);
        assert_eq!(task_item("- [ ]"), None);
        assert_eq!(task_item("[x] no marker"), None);
    }
}
