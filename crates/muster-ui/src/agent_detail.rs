//! Agent detail (wireframe 06, "intent, heartbeat, record"): what an agent is trying to
//! do, whether it is healthy, how long it has run without you against a tolerance, and
//! its track record, from what Muster records today.
//!
//! - **Intent** is its task's brief; its **plan** is the newest note it wrote with a
//!   Markdown task list (`- [ ]`, `- [x]`), ticked as it ticked them: its own word.
//! - **Heartbeat**: its claim's last 3 hours, notes as dots, and the lease ring. A renewal
//!   writes no event, so the sawtooth of past renewals isn't known; turns and tokens are
//!   not recorded at all.
//! - **Supervision**: the time since a person last acted on its task, an event or a note,
//!   or since the claim began; and since an orchestrator did. A person is an agent named
//!   `human` (`mac:human`): many workers report the kind `human`, so the kind alone says
//!   nothing. The orchestrator is the one the agent's record names (`orchestrator` in the
//!   agents list, which `rex-agent spawn` reports), and only its acts count. For a record
//!   that names none, one from before Muster kept it or of an agent started by hand, it is
//!   guessed: any other agent that acted on the task without holding it and wasn't started
//!   by a launcher (the agents list shows no `launcher`). Two limits of the guess: a worker
//!   started without a launcher reads as an orchestrator on a task it didn't hold, and an
//!   orchestrator that ran as `human` reads as a person. The **tolerance** is the median, over its record's
//!   closed tasks read in full, of each one's longest stretch, while a claim was held,
//!   without a person's touch: learned from the lane's history, as DESIGN.md P10 asks.
//! - **Track record**: the tasks held (now or last) by agents of its kind and model in its
//!   role, over 30 days ([`crate::focus::record`]): closed done, released, expired, taken
//!   back, and for work, the audits its closes were due. A close that followed a procedure is
//!   audited when its run says so ([`runs::audited`]). Any other is audited when an audit
//!   task links to it ([`focus::linked_audits`]); one that names its pull request in its
//!   holders' notes, with none linked, is a **missed audit**, counted as a failure; one
//!   whose work went up before audit tasks began ([`focus::before_audit_tasks`]) has no
//!   audit recorded and counts neither way.

use jiff::{SignedDuration, Timestamp};
use muster_api::{
    ActorView, AgentView, Growing, HistoryView, INBOX_UNREAD_OTHER_LABEL, NoteView, TaskView,
};
use muster_core::{Agent, AgentId, AgentKind, EventVerb, Outcome, TaskKind};

use crate::focus::{self, Make, Role};
use crate::markdown;
use crate::metrics::Scrape;
use crate::model::{Model, Yours};
use crate::runs;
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
    /// The orchestrator its record names; else, guessed, the one that last acted on its task
    /// since the claim began, or the first responder when the agents list names one.
    pub orchestrator: Option<AgentId>,
    /// Whether its record names the orchestrator, rather than it being guessed.
    pub recorded: bool,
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
    /// Of those, the ones whose newest audit closed done.
    pub passed: usize,
    /// The ones no audit task links to: missed, a failure.
    pub missed: usize,
    /// Closes done whose work went up before audit tasks began, with none linked: no
    /// audit recorded, not counted either way.
    pub before_audits: usize,
    /// Closes done whose links were read, due an audit or not.
    pub judged: usize,
    /// Closes done whose links weren't read: whether they had an audit isn't known.
    pub unjudged: usize,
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
    /// Whether its task's notes were read, in full or by the poll: without them, no
    /// note, plan or silence is known.
    pub notes_read: bool,
    /// When the notes shown aren't as of now, or there are none as the server was busy:
    /// what to say ([`Model::old_notes`]).
    pub notes_as_of: Option<String>,
    /// Up to when the notes were read; none when they never were.
    pub seen_until: Option<Timestamp>,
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
        let mut notes: Vec<NoteView> = full.map_or_else(
            || {
                task.as_ref()
                    .and_then(|t| s.details.iter().find(|d| d.task.id == t.id))
                    .and_then(|d| d.notes.clone())
                    .unwrap_or_default()
            },
            |d| d.notes.clone().unwrap_or_default(),
        );
        // A stranger's comment is the task's, and its screen has it: nothing of the agent.
        notes.retain(|n| !focus::is_outside(n));
        let events = full.and_then(|d| d.events.clone()).unwrap_or_default();
        let id = task.as_ref().map(|t| &t.id);
        let notes_read = full.is_some()
            || id.is_some_and(|id| {
                s.details
                    .iter()
                    .any(|d| d.task.id == *id && d.notes.is_some())
            });
        let notes_as_of = id.and_then(|id| m.old_notes(id, full.is_some()));
        let seen_until = match id.and_then(|id| s.busy_notes.get(id)) {
            Some(read_at) if full.is_none() => *read_at,
            _ if full.is_some() => id.and_then(|id| m.kept_until(id)).or(Some(m.now)),
            _ => notes_read.then_some(m.now),
        };
        let record_tasks = focus::record(s, agent, m.now);
        let group = |a: &AgentId| {
            a == agent
                || view.as_ref().is_some_and(|v| {
                    focus::agent_view(s, a).is_some_and(|o| Make::of(o) == Make::of(v))
                })
        };
        let (record, runs) = record(s, &record_tasks, &group);
        let touch = task.as_ref().and_then(|t| {
            let c = t.claim.as_ref()?;
            let holders = crate::provenance::holders(t, &events);
            let recorded = view.as_ref().and_then(|v| recorded_orchestrator(v));
            Some(touch(
                m,
                c.claimed_at,
                &events,
                &notes,
                recorded,
                &holders,
                &runs,
            ))
        });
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
            notes_read,
            notes_as_of,
            seen_until,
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

/// Whether `agent` is a person: it is named `human` (and, when listed, of kind `human`).
/// Workers that report the kind `human` aren't people.
pub fn is_person(s: &Snapshot, agent: &AgentId) -> bool {
    agent.name() == Agent::HUMAN
        && focus::agent_view(s, agent).is_none_or(|v| v.kind == Growing::Known(AgentKind::Human))
}

/// The orchestrator `view`'s record names, unless that is the agent itself.
fn recorded_orchestrator(view: &AgentView) -> Option<&AgentId> {
    view.orchestrator.as_ref().filter(|o| **o != view.agent)
}

/// Whether `agent`, acting on a task `holders` held, looks like its orchestrator, where the
/// holder's record names none: not a holder, not a person, and listed with no launcher (a launcher starts workers and auditors).
pub fn is_orchestrator(s: &Snapshot, agent: &AgentId, holders: &[AgentId]) -> bool {
    !holders.contains(agent)
        && !is_person(s, agent)
        && focus::agent_view(s, agent).is_some_and(|v| v.launcher.is_none())
}

/// Who made `e`, when an agent did.
fn actor(e: &HistoryView) -> Option<&AgentId> {
    match &e.actor {
        ActorView::Agent(a) => Some(a),
        ActorView::System(_) => None,
    }
}

/// When, and by whom, agents for which `who` holds last acted on the task since `from`:
/// an event they made or a note they wrote.
fn last_touch(
    from: Timestamp,
    events: &[HistoryView],
    notes: &[NoteView],
    who: impl Fn(&AgentId) -> bool,
) -> Option<(Timestamp, AgentId)> {
    let by_event = events
        .iter()
        .filter(|e| e.at >= from)
        .filter_map(|e| actor(e).filter(|a| who(a)).map(|a| (e.at, a.clone())));
    let by_note = notes
        .iter()
        .filter(|n| n.created_at >= from && who(&n.author))
        .map(|n| (n.created_at, n.author.clone()));
    by_event.chain(by_note).max_by_key(|(at, _)| *at)
}

/// Supervision of a claim that began at `claimed_at`, whose holder's record names the
/// orchestrator `recorded`, if any.
fn touch(
    m: &Model<'_>,
    claimed_at: Timestamp,
    events: &[HistoryView],
    notes: &[NoteView],
    recorded: Option<&AgentId>,
    holders: &[AgentId],
    runs: &[SignedDuration],
) -> Touch {
    let s = m.snapshot;
    let human = last_touch(claimed_at, events, notes, |a| is_person(s, a)).map(|(at, _)| at);
    let orchestrated = last_touch(claimed_at, events, notes, |a| {
        recorded.map_or_else(|| is_orchestrator(s, a, holders), |o| a == o)
    });
    let since = |at: Option<Timestamp>| m.now.duration_since(at.unwrap_or(claimed_at));
    let orchestrated_at = orchestrated.as_ref().map(|(at, _)| *at);
    Touch {
        since_human: since(human),
        since_orchestrator: since(orchestrated_at),
        human,
        orchestrator: recorded
            .cloned()
            .or_else(|| orchestrated.map(|(_, a)| a))
            .or_else(|| AgentDetail::orchestrator(m)),
        recorded: recorded.is_some(),
        orchestrated: orchestrated_at,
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
            (!steps.is_empty()).then_some(Plan {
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
    let (done, text) = match rest.strip_prefix("[ ]") {
        Some(t) => (false, t),
        None => (
            true,
            rest.strip_prefix("[x]")
                .or_else(|| rest.strip_prefix("[X]"))?,
        ),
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
    let person = |a: &AgentId| is_person(s, a);
    let began = focus::audits_began(&s.tasks);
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
        let (stretches, held) = stretches(events, &person);
        claims.extend(held);
        if closed && let Some(longest) = stretches.into_iter().max() {
            runs.push(longest);
        }
        if done && focus::role(t) == Role::Worker && t.kind.known() != Some(&TaskKind::Epic) {
            audits(&mut r, s, t, events, notes, began);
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
/// claim, from its start (or revival) to its end, cut where a person acted while it was
/// held. A person's act while nobody held it (a link, an unblock, a close after a
/// release) starts nothing: that wait isn't a worker running unsupervised.
fn stretches(
    events: &[HistoryView],
    person: &dyn Fn(&AgentId) -> bool,
) -> (Vec<SignedDuration>, Vec<SignedDuration>) {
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
            _ if actor(e).is_some_and(person) => {
                if let Some(at) = start {
                    stretches.push(e.at.duration_since(at));
                    start = Some(e.at);
                }
            }
            _ => {}
        }
    }
    (stretches, held)
}

/// A close done by work: audited when an audit task links to it, its newest audit's
/// outcome counting; with none linked, no audit recorded when its work went up before
/// audit tasks began, else missed when its holders' notes name its pull request. Its links
/// unread, nothing is known.
fn audits(
    r: &mut Record,
    s: &Snapshot,
    t: &TaskView,
    events: &[HistoryView],
    notes: &[NoteView],
    began: Option<Timestamp>,
) {
    // A run says itself whether its audit passed: that one isn't linked, and the merge gate
    // asked for it.
    if let Some(passed) = runs::audited(&s.tasks, t) {
        r.judged += 1;
        r.due += 1;
        if passed {
            r.audited += 1;
            r.passed += 1;
        } else {
            r.missed += 1;
        }
        return;
    }
    let Some(links) = focus::links_of(s, &t.id) else {
        r.unjudged += 1;
        return;
    };
    r.judged += 1;
    if let Some(newest) = focus::linked_audits(&s.tasks, &t.id, links).last() {
        r.due += 1;
        r.audited += 1;
        if newest.outcome == Some(Growing::Known(Outcome::Done)) {
            r.passed += 1;
        }
        return;
    }
    let closed = events
        .iter()
        .rev()
        .find(|e| e.verb == Growing::Known(EventVerb::Closed))
        .map_or(t.updated_at, |e| e.at);
    let holders = crate::provenance::holders(t, events);
    let pr = focus::worker_pr(t.report.as_deref(), notes, &holders);
    let named = pr.and_then(|(_, at)| at);
    if focus::before_audit_tasks(named, closed, began) {
        r.before_audits += 1;
        return;
    }
    if pr.is_some() {
        r.due += 1;
        r.missed += 1;
    }
}

/// `agent`'s unread notices from `/metrics` (`muster_inbox_unread`), which names only the
/// inboxes that hold some: 0 when they were counted, all of them are named and this agent's,
/// which the server lists, isn't; none when that can't be told.
fn unread(s: &Snapshot, agent: &AgentId) -> Option<f64> {
    let scrape = Scrape::parse(s.metrics.as_deref()?);
    let of = |label: &str| scrape.sum_by("muster_inbox_unread", "agent", label);
    let unnamed = of(INBOX_UNREAD_OTHER_LABEL).unwrap_or(0.0);
    let counted = scrape.has("muster_inbox_unread") && unnamed <= 0.0;
    of(&agent.to_string())
        .or_else(|| (counted && focus::agent_view(s, agent).is_some()).then_some(0.0))
}

#[cfg(test)]
mod tests {
    use jiff::{SignedDuration, Timestamp};
    use muster_api::HistoryView;
    use muster_core::AgentId;

    use super::{Record, median, stretches, tally, task_item};

    /// An event `verb` by `who` at minute `min` of a day.
    fn event(verb: &str, who: &str, min: i64) -> HistoryView {
        let at =
            "2026-12-08T08:00:00Z".parse::<Timestamp>().unwrap() + SignedDuration::from_mins(min);
        serde_json::from_value(serde_json::json!({
            "id": format!("e{min}"), "task": "mus-1", "actor": {"agent": who},
            "verb": verb, "at": at.to_string()
        }))
        .unwrap()
    }

    fn person(a: &AgentId) -> bool {
        a.name() == "human"
    }

    fn mins(v: &[SignedDuration]) -> Vec<i64> {
        v.iter().map(SignedDuration::as_mins).collect()
    }

    #[test]
    fn a_persons_act_cuts_a_claimed_stretch_and_starts_none_while_nobody_holds_it() {
        let events = [
            event("claimed", "mac:w", 0),
            event("note_added", "mac:human", 30),
            event("released", "mac:w", 100),
            // The orchestrator, as mac:human, links and closes hours after the release.
            event("linked", "mac:human", 200),
            event("closed", "mac:human", 500),
        ];
        let (runs, held) = stretches(&events, &person);
        assert_eq!(mins(&runs), [30, 70]);
        assert_eq!(mins(&held), [100]);
        // Another agent's note cuts nothing.
        let events = [
            event("claimed", "mac:w", 0),
            event("note_added", "mac:orchestrator", 30),
            event("closed", "mac:w", 90),
        ];
        assert_eq!(mins(&stretches(&events, &person).0), [90]);
    }

    #[test]
    fn released_by_its_holder_or_taken_back_by_another() {
        let events = [
            event("claimed", "mac:w", 0),
            event("released", "mac:w", 10),
            event("claimed", "mac:w", 20),
            event("released", "mac:w", 30),
            event("claimed", "mac:w", 40),
            event("released", "mac:human", 50),
            event("claimed", "mac:w", 60),
            event("expired", "mac:w", 70),
        ];
        let mut r = Record::default();
        tally(&mut r, &events, &|a: &AgentId| a.name() == "w");
        assert_eq!((r.released, r.taken_back, r.expired), (2, 1, 1));
    }

    #[test]
    fn the_median_of_an_even_count_is_the_lower_middle() {
        let d = |m: i64| SignedDuration::from_mins(m);
        assert_eq!(median(&[d(40), d(10), d(30), d(20)]), d(20));
        assert_eq!(median(&[d(3), d(1), d(2)]), d(2));
        assert_eq!(median(&[d(5)]), d(5));
    }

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
