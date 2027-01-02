//! Task detail (wireframe 05, "what backs this close"): the evidence ladder, each fact
//! marked by who says so, claimed versus verified acceptance, the provenance chain, the
//! claims, the task's lane and who was told, worked out from what a task records today.
//!
//! A task that follows a procedure ([ADR 0010]) has its run for a ladder: a rung a step, each
//! enforced by `musterd` or reported by an agent ([`crate::runs::Ladder`]). Nothing about it is
//! worked out here: the audited head is the merged one because the `merge` gate says so.
//!
//! For any other task, Muster records events (it saw them), notes and reports (an agent's own
//! word) and tasks (an audit is a task labelled `audit`, linked `relates_to` to the task it
//! audits, as the audit procedure links it). It has no CI result, no merge and no audited head
//! for one, so its ladder draws CI and merge as not recorded, and nothing here calls GitHub.
//! Every rule is fixed and stated where it is applied; none is a model.
//!
//! [ADR 0010]: ../../../docs/decisions/0010-procedures.md

use jiff::{SignedDuration, Timestamp};
use muster_api::{
    ActorView, Growing, HistoryView, LinkView, NoteView, NoticeView, TaskDetail, TaskView,
};
use muster_core::{
    AgentId, BlockedOn, EventVerb, LinkKind, NoteKind, Outcome, Status, TaskId, TaskKind,
};

use crate::debrief::LaneMark;
use crate::focus::{self, Role};
use crate::graphic::{Rung, SpanKind};
use crate::markdown;
use crate::model::{Display, Model};
use crate::runs::{self, At, Ladder, Served};
use crate::snapshot::Answer;
use crate::theme::Ink;

/// Who says a fact is so: the four kinds of source of DESIGN.md P6.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    /// Muster saw it: an event, a task's record.
    Muster,
    /// Evidence an agent reported to a gate of the task's run, and Muster shape-checked.
    Recorded,
    /// An agent's own word: its report, its notes.
    Said,
    /// Looked up live by the UI, never stored: the UI makes no such lookup yet.
    Live,
}

impl Source {
    /// Every source, in the legend's order.
    pub const ALL: [Self; 4] = [Self::Muster, Self::Recorded, Self::Said, Self::Live];

    /// Its mark: ● an event, □ recorded evidence, ◌ an agent's word, ○ a live lookup.
    pub const fn glyph(self) -> char {
        match self {
            Self::Muster => '●',
            Self::Recorded => '□',
            Self::Said => '◌',
            Self::Live => '○',
        }
    }

    /// Its mark's ink: an agent's word in ochre, as the wireframe's amber.
    pub const fn ink(self) -> Ink {
        match self {
            Self::Said => Ink::Warn,
            Self::Live => Ink::Fg3,
            Self::Muster | Self::Recorded => Ink::Fg2,
        }
    }

    /// What it means, in the legend.
    pub const fn words(self) -> &'static str {
        match self {
            Self::Muster => "Muster saw it (an event)",
            Self::Recorded => "recorded evidence (shape-checked)",
            Self::Said => "an agent says so (the worker, the auditor)",
            Self::Live => "looked up live, not stored",
        }
    }

    /// Its short label beside a step.
    pub const fn short(self) -> &'static str {
        match self {
            Self::Muster => "Muster saw it",
            Self::Recorded => "recorded",
            Self::Said => "agent says",
            Self::Live => "live",
        }
    }
}

/// How much of the task's story was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Story {
    /// Every note and event (`?notes=true&events=true`, each page followed).
    Full,
    /// Only what the poll reads: its events since your last look, at `since`, and its
    /// notes if it is claimed or waits on you.
    Partial {
        /// From when its events were read.
        since: Option<Timestamp>,
    },
}

/// One step of the provenance chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    /// When.
    pub at: Timestamp,
    /// What happened.
    pub what: String,
    /// Who did it, or which part of `musterd`.
    pub who: String,
    /// More, at the right: a field, the source's detail.
    pub detail: String,
    /// Who says so.
    pub source: Source,
    /// Its ink: red for an expiry, indigo for a block on you, ochre for a doubt.
    pub ink: Ink,
}

/// An acceptance criterion and who vouches for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Criterion {
    /// The criterion, Markdown removed.
    pub text: String,
    /// Whether the task's closing report claims it: a criterion is claimed by the report
    /// of a task closed done, and open before. Muster records no verification of a single
    /// criterion yet.
    pub claimed: bool,
}

/// An audit of the task: an audit task linked to it ([`focus::linked_audits`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Audit {
    /// The audit task.
    pub task: TaskId,
    /// Its display status.
    pub display: Display,
    /// How it closed, when it did.
    pub outcome: Option<String>,
    /// When it closed: its `closed` event when it was read in full, else its last change.
    pub closed_at: Option<Timestamp>,
    /// Notes its holders (the agents that claimed it) wrote on this task after the audit
    /// closed, before this task closed: work after the audit, so it may not cover the
    /// head that merged. The orchestrator's and the auditor's notes don't count.
    pub after: usize,
}

impl Audit {
    /// Whether the audit may no longer cover the head that merged: it closed done, and
    /// the task's agents wrote after it (GitHub's stale-approval rule, applied to what
    /// Muster records). An audit that didn't pass can't go stale.
    pub fn stale(&self) -> bool {
        self.passed() && self.closed_at.is_some() && self.after > 0
    }

    /// Whether it closed done.
    pub fn passed(&self) -> bool {
        self.outcome.as_deref() == Some("done")
    }
}

/// One of the task's edges, seen from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkRow {
    /// `parent`, `child`, `blocks`, `blocked by`, `relates`, `duplicates`; `awaits` a task its
    /// run's step created, or `serves` the one whose run created it.
    pub kind: String,
    /// The task at its other end.
    pub other: TaskId,
    /// That task's display status, when it is in the list.
    pub display: Option<Display>,
    /// Its title.
    pub title: String,
}

/// One claim of the task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimRow {
    /// Its epoch.
    pub epoch: u32,
    /// Its holder.
    pub agent: AgentId,
    /// When it began, or was revived.
    pub from: Timestamp,
    /// When it ended; none while it is held.
    pub to: Option<Timestamp>,
    /// How it ended (`expired`, `released`, `closed`, `blocked`), or `held`.
    pub end: &'static str,
    /// It was revived after its lease ran out.
    pub revived: bool,
}

/// The task's lane: its events on a time axis.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LaneFacts {
    /// Where the axis starts: the task's creation.
    pub from: Option<Timestamp>,
    /// Where it ends: its close, or now.
    pub to: Option<Timestamp>,
    /// Claims held (a bar) and leases lapsed until a revival (dashes).
    pub spans: Vec<(Timestamp, Timestamp, SpanKind)>,
    /// Marks, each with its label over the lane.
    pub marks: Vec<(Timestamp, LaneMark, String)>,
    /// How many events.
    pub events: usize,
}

/// What of a task was read: of what wasn't, none being shown says nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reading {
    /// Its notes, in full or by the poll.
    pub notes: bool,
    /// Its links: without them, whether it has an audit isn't known.
    pub links: bool,
    /// When the notes shown aren't as of now, or there are none as the server was busy:
    /// what to say ([`Model::old_notes`]).
    pub notes_as_of: Option<String>,
}

impl Reading {
    /// What was read of task `id`, `full` being its full read.
    fn of(m: &Model<'_>, id: &TaskId, full: Option<&TaskDetail>) -> Self {
        let s = m.snapshot;
        Self {
            notes: full.is_some()
                || s.details
                    .iter()
                    .any(|d| d.task.id == *id && d.notes.is_some()),
            links: full.is_some() || focus::links_of(s, id).is_some(),
            notes_as_of: m.old_notes(id, full.is_some()),
        }
    }

    /// Takes "not yet" off each rung whose evidence wasn't read, and names them.
    fn mask(&self, rungs: &mut [Rung]) -> Vec<&'static str> {
        let mut unread = Vec::new();
        for (i, read) in [(1, self.notes), (2, self.notes), (4, self.links)] {
            if !read && rungs[i] == Rung::Todo {
                rungs[i] = Rung::Unrecorded;
                unread.push(RUNGS[i]);
            }
        }
        unread
    }
}

/// Task detail, worked out once per frame.
#[derive(Debug, Clone, PartialEq)]
pub struct Provenance {
    /// The task.
    pub task: TaskView,
    /// Its display status.
    pub display: Display,
    /// It is shown as waiting, but may be ready past the end of the server's list, which was
    /// cut: no link of its says what it waits for.
    pub maybe_ready: bool,
    /// Where its run waits for something other than the task's own work.
    pub gate: Option<At>,
    /// The `decision` step its run waits at for your answer, if it is at one.
    pub asks: Option<At>,
    /// How much of its story was read.
    pub story: Story,
    /// A full read's failure, in words.
    pub failure: Option<String>,
    /// The evidence ladder: its run's steps, or for a task that follows none claim, work, PR,
    /// CI, audit, merge, close.
    pub rungs: Vec<Rung>,
    /// The run it follows, or followed last, as its ladder.
    pub run: Option<Ladder>,
    /// The tasks that the run's steps created, each round's.
    pub served: Vec<Served>,
    /// The pull request its holders say is theirs ([`focus::worker_pr`]), and when it
    /// was first named.
    pub pr: Option<(u64, Timestamp)>,
    /// Its audits, oldest first: the audit tasks linked to it. The last is the one that
    /// counts; the ones before it were audits of an earlier head.
    pub audits: Vec<Audit>,
    /// It is work that closed done naming its pull request, after audit tasks began, and
    /// no audit task links to it: a missed audit.
    pub missed_audit: bool,
    /// It closed done, none links to it, and its work went up before audit tasks began
    /// ([`focus::before_audit_tasks`]): no audit recorded, which is neither a pass nor a
    /// miss.
    pub before_audits: bool,
    /// The acceptance criteria.
    pub criteria: Vec<Criterion>,
    /// Its notes in commit order.
    pub notes: Vec<NoteView>,
    /// What of it was read.
    pub read: Reading,
    /// The names of the rungs that wait on a read, neither reached nor missing.
    pub unread_rungs: Vec<&'static str>,
    /// The provenance chain, oldest first.
    pub steps: Vec<Step>,
    /// Its edges.
    pub links: Vec<LinkRow>,
    /// Its claims, oldest first.
    pub claims: Vec<ClaimRow>,
    /// How long its claims were held, and how long its leases lapsed.
    pub held: SignedDuration,
    /// How long its leases lapsed before a revival.
    pub lapsed: SignedDuration,
    /// The lane.
    pub lane: LaneFacts,
    /// Your notices that concern it (the unread page, and the one at your read
    /// position): other agents' inboxes aren't readable (DESIGN.md section 8, item 6).
    pub told: Vec<NoticeView>,
}

impl Provenance {
    /// Task `id` as of `m`, or none when it isn't in the task list.
    pub fn new(m: &Model<'_>, id: &TaskId) -> Option<Self> {
        let s = m.snapshot;
        let listed = s.tasks.iter().find(|t| t.id == *id)?;
        let full = s.dossiers.as_ref().and_then(|d| d.task(id));
        // A full read at another revision than the list's is drawn as it was read, so its
        // row, notes and events agree until the next read.
        let task = full
            .filter(|d| d.task.rev != listed.rev)
            .map_or_else(|| listed.clone(), |d| d.task.clone());
        let (story, notes, events) = story(m, id, full);
        let failure = s.dossiers.as_ref().and_then(|d| d.failure.clone());
        let display = m.display_of(&task);
        let closed_at = closed_at(&task, &events);
        let (claims, gaps) = claims(&task, &events);
        let holders = holders_of(&task, &claims);
        let pr = focus::worker_pr(task.report.as_deref(), &notes, &holders)
            .map(|(n, at)| (n, at.or(closed_at).unwrap_or(task.updated_at)));
        let read_links = full.map_or_else(
            || {
                focus::links_of(s, id)
                    .map(<[LinkView]>::to_vec)
                    .unwrap_or_default()
            },
            |d| d.links.clone(),
        );
        let run = Ladder::of(m, &task);
        let served = runs::served(m, id);
        // A run says itself which audit counts, and of which head.
        let mut linked = focus::linked_audits(&s.tasks, id, &read_links);
        linked.retain(|_| run.is_none());
        let audits: Vec<Audit> = linked
            .into_iter()
            .map(|a| audit_of(m, a, &notes, &holders, closed_at))
            .collect();
        let done = task.outcome == Some(Growing::Known(Outcome::Done));
        let read = Reading::of(m, id, full);
        let before_audits = done
            && run.is_none()
            && read.links
            && audits.is_empty()
            && closed_at.is_some_and(|closed| {
                let named = pr.map(|(_, at)| at);
                focus::before_audit_tasks(named, closed, focus::audits_began(&s.tasks))
            });
        let missed_audit = done
            && run.is_none()
            && read.links
            && audits.is_empty()
            && !before_audits
            && pr.is_some()
            && focus::role(&task) == Role::Worker
            && task.kind.known() != Some(&TaskKind::Epic);
        let mut rungs = rungs(
            &task,
            display,
            &claims,
            &notes,
            pr.is_some(),
            audits.last(),
            before_audits,
        );
        let mut unread_rungs = read.mask(&mut rungs);
        if run.is_some() {
            unread_rungs.clear();
        }
        let rungs = run.as_ref().map_or_else(|| rungs.to_vec(), Ladder::rungs);
        let links = links(m, &task, read_links);
        let end = closed_at.unwrap_or(m.now);
        let held = claims
            .iter()
            .map(|c| c.to.unwrap_or(end).duration_since(c.from))
            .sum();
        let lapsed = gaps.iter().map(|(a, b)| b.duration_since(*a)).sum();
        let mut steps = steps(m, &task, &events, &notes, pr, &audits, &links);
        steps.extend(served.iter().map(served_step));
        steps.sort_by_key(|s| s.at);
        let lane = lane(&task, &events, &claims, &gaps, closed_at, m.drawn_at.to);
        Some(Self {
            told: told(m, id),
            display,
            maybe_ready: read.links && maybe_ready(m, &task, display, &links),
            gate: runs::gate(s, &task),
            asks: runs::asks_at(s, &task),
            story,
            failure,
            rungs,
            run,
            served,
            pr,
            audits,
            missed_audit,
            before_audits,
            criteria: criteria(&task, done),
            notes,
            read,
            unread_rungs,
            steps,
            links,
            claims,
            held,
            lapsed,
            lane,
            task,
        })
    }

    /// The rungs Muster saw done.
    pub fn evidence(&self) -> usize {
        self.rungs.iter().filter(|r| **r == Rung::Done).count()
    }

    /// The rungs only an agent's word, or a stale audit, stands for.
    pub fn said(&self) -> usize {
        self.rungs
            .iter()
            .filter(|r| matches!(r, Rung::Said | Rung::Stale))
            .count()
    }

    /// Each rung's name.
    pub fn names(&self) -> Vec<&str> {
        self.run.as_ref().map_or_else(
            || RUNGS.to_vec(),
            |run| run.steps.iter().map(|s| s.name.as_str()).collect(),
        )
    }

    /// The rungs Muster has no record of.
    pub fn unrecorded(&self) -> usize {
        self.rungs
            .iter()
            .filter(|r| **r == Rung::Unrecorded)
            .count()
            - self.unread_rungs.len()
    }

    /// The names of the rungs not recorded: `CI, merge`, and the audit's for a close
    /// from before audit tasks.
    pub fn unrecorded_names(&self) -> String {
        RUNGS
            .iter()
            .zip(&self.rungs)
            .filter(|(name, r)| **r == Rung::Unrecorded && !self.unread_rungs.contains(name))
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The audit that counts: the newest linked.
    pub fn audit(&self) -> Option<&Audit> {
        self.audits.last()
    }

    /// The evidence count's line: how many rungs each source stands for.
    pub fn counts(&self) -> String {
        if let Some(run) = &self.run {
            let of = |source| {
                run.steps
                    .iter()
                    .filter(|s| s.source == Some(source))
                    .count()
            };
            let mut counts = format!(
                "{} · {} enforced · {} reported",
                run.procedure,
                of(Source::Muster),
                of(Source::Recorded)
            );
            if !run.folded.is_empty() {
                counts.push_str(" · earlier rounds: ");
                counts.push_str(&run.folded);
            }
            if !run.known {
                counts.push_str(" · the steps after it aren't read yet");
            }
            return counts;
        }
        let mut counts = format!(
            "{} Muster saw · {} an agent's word · {} not recorded ({})",
            self.evidence(),
            self.said(),
            self.unrecorded(),
            self.unrecorded_names()
        );
        if !self.unread_rungs.is_empty() {
            counts.push_str(" · not read yet: ");
            counts.push_str(&self.unread_rungs.join(", "));
        }
        counts
    }

    /// The agent holding the task, or the last one that did.
    pub fn holder(&self) -> Option<&AgentId> {
        crate::focus::holder(&self.task)
    }
}

/// The acceptance criteria of `task`, each claimed by its report once it closed `done`.
fn criteria(task: &TaskView, done: bool) -> Vec<Criterion> {
    let reported = task.report.as_deref().is_some_and(|r| !r.trim().is_empty());
    let criterion = |text: &String| Criterion {
        text: markdown::flat(text),
        claimed: done && reported,
    };
    task.acceptance.iter().map(criterion).collect()
}

/// The names of the ladder's rungs.
pub const RUNGS: [&str; 7] = ["claim", "work", "PR", "CI", "audit", "merge", "close"];

/// The task's notes and events, and how much of its story they are: a full read when
/// there is one, else the poll's notes and its events since your last look.
fn story(
    m: &Model<'_>,
    id: &TaskId,
    full: Option<&TaskDetail>,
) -> (Story, Vec<NoteView>, Vec<HistoryView>) {
    if let Some(d) = full {
        return (
            Story::Full,
            d.notes.clone().unwrap_or_default(),
            d.events.clone().unwrap_or_default(),
        );
    }
    let notes = m
        .snapshot
        .details
        .iter()
        .find(|d| d.task.id == *id)
        .and_then(|d| d.notes.clone())
        .unwrap_or_default();
    let (since, events) = match &m.snapshot.history {
        Some(Answer::Answered(h)) => (
            Some(h.since),
            h.tasks
                .iter()
                .find(|t| t.task == *id)
                .map(|t| t.events.clone())
                .unwrap_or_default(),
        ),
        _ => (None, Vec::new()),
    };
    (Story::Partial { since }, notes, events)
}

/// When the task closed: its last close event, else its last change.
fn closed_at(task: &TaskView, events: &[HistoryView]) -> Option<Timestamp> {
    if task.status.known() != Some(&Status::Closed) {
        return None;
    }
    events
        .iter()
        .rev()
        .find(|e| e.verb == Growing::Known(EventVerb::Closed))
        .map_or(Some(task.updated_at), |e| Some(e.at))
}

/// The agents that held the task: its claims' holders, and the one it records last.
pub(crate) fn holders_of(task: &TaskView, claims: &[ClaimRow]) -> Vec<AgentId> {
    let mut out: Vec<AgentId> = claims.iter().map(|c| c.agent.clone()).collect();
    out.extend(focus::holder(task).cloned());
    out.sort();
    out.dedup();
    out
}

/// The agents that held `task`, from its claim events and its record.
pub fn holders(task: &TaskView, events: &[HistoryView]) -> Vec<AgentId> {
    holders_of(task, &claims(task, events).0)
}

/// Audit task `t` of the task, with the notes `holders` wrote on the audited task after
/// it closed and before the audited task did.
fn audit_of(
    m: &Model<'_>,
    t: &TaskView,
    notes: &[NoteView],
    holders: &[AgentId],
    closed_at: Option<Timestamp>,
) -> Audit {
    let display = m.display_of(t);
    let read = m.snapshot.dossiers.as_ref().and_then(|d| d.task(&t.id));
    let done_at = (display == Display::Closed).then(|| {
        read.and_then(|d| d.events.as_deref())
            .and_then(|ev| {
                ev.iter()
                    .rev()
                    .find(|e| e.verb == Growing::Known(EventVerb::Closed))
            })
            .map_or(t.updated_at, |e| e.at)
    });
    let after = done_at.map_or(0, |at| {
        notes
            .iter()
            .filter(|n| n.created_at > at && closed_at.is_none_or(|c| n.created_at < c))
            .filter(|n| holders.contains(&n.author))
            .count()
    });
    Audit {
        task: t.id.clone(),
        display,
        outcome: t.outcome.as_ref().map(growing_words),
        closed_at: done_at,
        after,
    }
}

/// A value of a growing set in words: its name, or the name a newer server sent.
fn growing_words<T>(g: &Growing<T>) -> String
where
    Growing<T>: std::fmt::Display,
{
    g.to_string()
}

/// The agent a claim event names: its `after`'s claim (a claim, a revival) or its
/// `before`'s (an expiry, a release), else its actor.
fn claim_agent(e: &HistoryView, side_after: bool) -> Option<AgentId> {
    let side = if side_after { &e.after } else { &e.before };
    side.as_ref()
        .and_then(|v| v.get("claim"))
        .and_then(|c| c.get("agent"))
        .and_then(|a| a.as_str())
        .and_then(|a| a.parse().ok())
        .or_else(|| match &e.actor {
            ActorView::Agent(a) => Some(a.clone()),
            ActorView::System(_) => None,
        })
}

/// The epoch a claim event's `after` names.
fn claim_epoch(e: &HistoryView) -> Option<u32> {
    e.after
        .as_ref()
        .and_then(|v| v.get("claim"))
        .and_then(|c| c.get("epoch"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
}

/// The task's claims from its events, oldest first, and its lapses (an expiry to the
/// revival that followed it). Without claim events, its claim as the task records it.
fn claims(task: &TaskView, events: &[HistoryView]) -> (Vec<ClaimRow>, Vec<(Timestamp, Timestamp)>) {
    let mut rows: Vec<ClaimRow> = Vec::new();
    let mut lapses = Vec::new();
    let mut expired: Option<Timestamp> = None;
    let mut epoch = 0;
    for e in events {
        let Some(&verb) = e.verb.known() else {
            continue;
        };
        let open = rows.last_mut().filter(|r| r.to.is_none());
        match verb {
            EventVerb::Claimed | EventVerb::Revived => {
                let revived = verb == EventVerb::Revived;
                if !revived {
                    epoch += 1;
                }
                if let Some(r) = open {
                    r.to = Some(e.at);
                    r.end = "expired";
                }
                if revived && let Some(at) = expired.take() {
                    lapses.push((at, e.at));
                }
                let Some(agent) = claim_agent(e, true) else {
                    continue;
                };
                rows.push(ClaimRow {
                    epoch: claim_epoch(e).unwrap_or(epoch),
                    agent,
                    from: e.at,
                    to: None,
                    end: "held",
                    revived,
                });
            }
            EventVerb::Expired | EventVerb::Released | EventVerb::Closed | EventVerb::Blocked => {
                if let Some(r) = open {
                    r.to = Some(e.at);
                    r.end = match verb {
                        EventVerb::Expired => "expired",
                        EventVerb::Released => "released",
                        EventVerb::Closed => "closed",
                        _ => "blocked",
                    };
                }
                expired = (verb == EventVerb::Expired).then_some(e.at);
            }
            _ => {}
        }
    }
    if let Some(c) = &task.claim
        && !rows.iter().any(|r| r.to.is_none())
    {
        rows.push(ClaimRow {
            epoch: c.epoch.get(),
            agent: c.agent.clone(),
            from: c.claimed_at,
            to: None,
            end: "held",
            revived: false,
        });
    }
    (rows, lapses)
}

/// The evidence ladder from what the task records.
fn rungs(
    task: &TaskView,
    display: Display,
    claims: &[ClaimRow],
    notes: &[NoteView],
    pr: bool,
    audit: Option<&Audit>,
    before_audits: bool,
) -> [Rung; 7] {
    let claimed = task.claim_epoch.get() > 0 || !claims.is_empty();
    let first_claim = claims.first().map(|c| c.from);
    // What people write on the pull request is no work on the task, a stranger's or the owner's.
    let relayed =
        |n: &NoteView| matches!(n.kind.known(), Some(NoteKind::Comment | NoteKind::Outside));
    let worked = notes
        .iter()
        .any(|n| !relayed(n) && first_claim.is_some_and(|at| n.created_at >= at))
        || task.outcome == Some(Growing::Known(Outcome::Done));
    let done = |yes: bool| if yes { Rung::Done } else { Rung::Todo };
    let mut rungs = [
        done(claimed),
        done(worked),
        if pr { Rung::Said } else { Rung::Todo },
        Rung::Unrecorded,
        match audit {
            Some(a) if a.passed() && a.stale() => Rung::Stale,
            Some(a) if a.passed() => Rung::Done,
            Some(a) if matches!(a.display, Display::Claimed | Display::OnYou) => Rung::Current,
            None if before_audits => Rung::Unrecorded,
            _ => Rung::Todo,
        },
        Rung::Unrecorded,
        done(display == Display::Closed),
    ];
    // What the holder is on now, or what waits on you: the first rung not reached.
    let now = match display {
        Display::Claimed => Some(Rung::Current),
        Display::OnYou => Some(Rung::Paused),
        _ => None,
    };
    if let Some(mark) = now
        && let Some(r) = rungs.iter_mut().find(|r| **r == Rung::Todo)
    {
        *r = mark;
    }
    rungs
}

/// [`Provenance::maybe_ready`] of `task`, whose edges are all in `links`.
fn maybe_ready(m: &Model<'_>, task: &TaskView, display: Display, links: &[LinkRow]) -> bool {
    let waits = links.iter().any(|l| match l.kind.as_str() {
        "blocked by" => l.display != Some(Display::Closed),
        "parent" => l.display == Some(Display::Deferred),
        _ => false,
    });
    m.snapshot.ready_cut()
        && runs::gate(m.snapshot, task).is_none()
        && display == Display::Waiting
        && task.status.known() == Some(&Status::Open)
        && task.kind.known() != Some(&TaskKind::Epic)
        && !waits
}

/// The task's edges, seen from it, parents first.
fn links(m: &Model<'_>, task: &TaskView, links: Vec<LinkView>) -> Vec<LinkRow> {
    let mut rows: Vec<LinkRow> = links
        .into_iter()
        .filter(|l| l.from == task.id || l.to == task.id)
        .map(|l| {
            let out = l.from == task.id;
            let other = if out { l.to.clone() } else { l.from.clone() };
            let kind = match (l.kind.known(), out) {
                (Some(LinkKind::ParentOf), true) => "child".to_owned(),
                (Some(LinkKind::ParentOf), false) => "parent".to_owned(),
                (Some(LinkKind::Blocks), true) => "blocks".to_owned(),
                (Some(LinkKind::Blocks), false) => "blocked by".to_owned(),
                (Some(LinkKind::Duplicates), true) => "duplicates".to_owned(),
                (Some(LinkKind::Duplicates), false) => "duplicated by".to_owned(),
                (Some(LinkKind::RelatesTo), _) => "relates".to_owned(),
                _ => growing_words(&l.kind),
            };
            let t = m.snapshot.tasks.iter().find(|t| t.id == other);
            LinkRow {
                kind,
                display: t.map(|t| m.display_of(t)),
                title: t.map(|t| t.title.as_str().to_owned()).unwrap_or_default(),
                other,
            }
        })
        .collect();
    // What a run's step created, and the run it was created for, aren't links: the tasks'
    // own records say them.
    let mut beside = |kind: &str, t: &TaskView| {
        rows.push(LinkRow {
            kind: kind.to_owned(),
            other: t.id.clone(),
            display: Some(m.display_of(t)),
            title: t.title.as_str().to_owned(),
        });
    };
    for t in &m.snapshot.tasks {
        if task.serves.as_ref().is_some_and(|s| s.task == t.id) {
            beside("serves", t);
        } else if task
            .procedure
            .as_ref()
            .is_some_and(|r| r.awaits.as_ref() == Some(&t.id))
        {
            beside("awaits", t);
        }
    }
    let order = |k: &str| match k {
        "serves" | "awaits" | "parent" => 0,
        "blocked by" => 1,
        "blocks" => 2,
        "child" => 3,
        _ => 4,
    };
    rows.sort_by(|a, b| {
        order(&a.kind)
            .cmp(&order(&b.kind))
            .then(a.other.cmp(&b.other))
    });
    rows
}

/// Who made an event, in words.
fn actor(e: &HistoryView) -> String {
    match &e.actor {
        ActorView::Agent(a) => a.to_string(),
        ActorView::System(s) => growing_words(s),
    }
}

/// Who created the task, or nothing when that wasn't recorded.
fn creator(task: &TaskView) -> String {
    task.created_by
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default()
}

/// Whether `e` is the `created` event an import wrote: its actor is the importer, who isn't
/// the task's creator.
fn imported(e: &HistoryView) -> bool {
    e.verb.known() == Some(&EventVerb::Created)
        && e.after
            .as_ref()
            .and_then(|a| a.get("imported"))
            .and_then(serde_json::Value::as_bool)
            == Some(true)
}

/// An event as a step: what happened, at the right its detail, and its ink. Notes are
/// left to the notes' own steps, and edits and links to the lane.
fn event_step(task: &TaskView, e: &HistoryView) -> Option<(String, String, Ink)> {
    let Some(&verb) = e.verb.known() else {
        return Some((growing_words(&e.verb), String::new(), Ink::Fg));
    };
    Some(match verb {
        EventVerb::Created => (
            "created".to_owned(),
            format!("rev 1 · p{}", task.priority.get()),
            Ink::Fg,
        ),
        EventVerb::Claimed => {
            let epoch = claim_epoch(e).map_or_else(String::new, |n| format!(", epoch {n}"));
            (format!("claimed{epoch}"), String::new(), Ink::Fg)
        }
        EventVerb::Expired => (
            "lease expired".to_owned(),
            "renewals stopped".to_owned(),
            Ink::Alarm,
        ),
        EventVerb::Revived => (
            "revived".to_owned(),
            "the same holder; nobody took it".to_owned(),
            Ink::Fg,
        ),
        EventVerb::Released => ("released".to_owned(), String::new(), Ink::Fg),
        EventVerb::Closed => {
            let outcome = e
                .after
                .as_ref()
                .and_then(|a| a.get("outcome"))
                .and_then(|o| o.as_str())
                .map(str::to_owned)
                .or_else(|| task.outcome.as_ref().map(growing_words))
                .unwrap_or_default();
            (
                format!("closed {outcome}").trim_end().to_owned(),
                String::new(),
                Ink::Fg,
            )
        }
        EventVerb::Blocked => {
            let on = e
                .after
                .as_ref()
                .and_then(|a| a.get("blocked"))
                .and_then(|b| b.get("on"))
                .and_then(|o| o.as_str())
                .unwrap_or("something");
            let ink = if on == "person" { Ink::You } else { Ink::Fg };
            (format!("blocked on {on}"), String::new(), ink)
        }
        EventVerb::Unblocked => ("unblocked".to_owned(), String::new(), Ink::Fg),
        EventVerb::Reopened => ("reopened".to_owned(), String::new(), Ink::Fg),
        EventVerb::Deferred => ("deferred".to_owned(), String::new(), Ink::Fg),
        EventVerb::Edited
        | EventVerb::Linked
        | EventVerb::Unlinked
        | EventVerb::Placed
        | EventVerb::NoteAdded => return None,
        verb if verb.records_run() => return run_step(verb, e),
        EventVerb::DecisionRaised | EventVerb::DecisionAnswered => {
            return decision_step(verb, e);
        }
        _ => (growing_words(&e.verb), String::new(), Ink::Fg),
    })
}

/// A key of an event's `before` or `after`, as text.
fn field<'e>(side: Option<&'e serde_json::Value>, key: &str) -> Option<&'e str> {
    side?.get(key)?.as_str()
}

/// An event of the task's run as a step: `ci passed → audit`, with the reason it was sent back.
fn run_step(verb: EventVerb, e: &HistoryView) -> Option<(String, String, Ink)> {
    let (before, after) = (e.before.as_ref(), e.after.as_ref());
    let to = field(after, "step")?;
    let from = field(before, "step").unwrap_or(to);
    let round = after
        .and_then(|a| a.get("round"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(1);
    let head = field(after, "head").map(|head| format!("head {}", runs::short_head(head)));
    let reason = field(after, "reason").map_or_else(String::new, |why| {
        format!(": {}", markdown::first_sentence(why))
    });
    let done = field(after, "ended").is_some();
    let (what, ink) = match verb {
        EventVerb::ProcedureStarted => {
            let name = field(after, "name").unwrap_or("a procedure");
            (format!("{name} started at {to}"), Ink::Fg)
        }
        EventVerb::StepReported => ("a new head reported".to_owned(), Ink::Fg),
        EventVerb::StepPassed if done => (format!("{from} passed → done"), Ink::Fg),
        EventVerb::StepPassed => (format!("{from} passed → {to} {round}"), Ink::Fg),
        EventVerb::StepFailed => (format!("{from} failed → {to} {round}{reason}"), Ink::Warn),
        EventVerb::StepReset if from == to => (format!("{to} restarted, round {round}"), Ink::Fg),
        EventVerb::StepReset => (format!("{from} reset → {to} {round}"), Ink::Fg),
        EventVerb::StepBreached => (format!("run breached at {to}"), Ink::Alarm),
        EventVerb::ProcedureDetached => (format!("run detached at {to}{reason}"), Ink::Warn),
        EventVerb::ProcedureEnded => (format!("run abandoned at {to}"), Ink::Fg),
        _ => (growing_words(&e.verb), Ink::Fg),
    };
    Some((what, head.unwrap_or_default(), ink))
}

/// The decision an event raises or answers, and whether it is one for a person.
fn decision_of(e: &HistoryView) -> Option<(&serde_json::Value, bool)> {
    let decision = e.after.as_ref()?.get("decision")?;
    Some((decision, field(Some(decision), "to") == Some("person")))
}

/// A question raised on the task, or its answer, as a step.
fn decision_step(verb: EventVerb, e: &HistoryView) -> Option<(String, String, Ink)> {
    let (decision, to_you) = decision_of(e)?;
    let n = decision.get("n").and_then(serde_json::Value::as_u64)?;
    let text = |key| field(Some(decision), key).map_or_else(String::new, markdown::first_sentence);
    let to = field(Some(decision), "to").unwrap_or("an agent");
    let to = if to_you { "you" } else { to };
    Some(if verb == EventVerb::DecisionRaised {
        let ink = if to_you { Ink::You } else { Ink::Fg };
        let what = format!("question {n} to {to}: {}", text("question"));
        (what, "a question".to_owned(), ink)
    } else {
        let what = format!("question {n} answered: {}", text("answer"));
        (what, "an answer".to_owned(), Ink::Fg)
    })
}

/// A task that a step of the run created, and how it stands.
fn served_step(s: &Served) -> Step {
    let state = s
        .outcome
        .as_ref()
        .map_or_else(|| s.display.name().to_owned(), |o| format!("closed {o}"));
    Step {
        at: s.at,
        what: format!("{} {}: {} {state}", s.step, s.round, s.task),
        who: s
            .holder
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default(),
        detail: "the run's task".to_owned(),
        source: Source::Muster,
        ink: Ink::Fg,
    }
}

/// The provenance chain, oldest first: the events, the notes that are findings,
/// questions and reports, the pull request named, its audit, and the tasks the close
/// unblocked.
fn steps(
    m: &Model<'_>,
    task: &TaskView,
    events: &[HistoryView],
    notes: &[NoteView],
    pr: Option<(u64, Timestamp)>,
    audits: &[Audit],
    links: &[LinkRow],
) -> Vec<Step> {
    let mut out = Vec::new();
    let muster = |at, (what, detail, ink): (String, String, Ink), who: String| Step {
        at,
        what,
        who,
        detail,
        source: Source::Muster,
        ink,
    };
    if !events
        .iter()
        .any(|e| e.verb == Growing::Known(EventVerb::Created))
    {
        out.push(muster(
            task.created_at,
            (
                "created".to_owned(),
                "the task's record".to_owned(),
                Ink::Fg,
            ),
            creator(task),
        ));
    }
    for e in events {
        if let Some((what, detail, ink)) = event_step(task, e) {
            let (detail, who) = if imported(e) {
                (format!("imported by {}", actor(e)), creator(task))
            } else {
                (detail, actor(e))
            };
            out.push(muster(e.at, (what, detail, ink), who));
        }
    }
    for n in notes {
        let kind = n.kind.known();
        if !matches!(
            kind,
            Some(NoteKind::Finding | NoteKind::Question | NoteKind::Report)
        ) {
            continue;
        }
        out.push(Step {
            at: n.created_at,
            what: format!(
                "{}: {}",
                growing_words(&n.kind),
                markdown::first_sentence(&n.body)
            ),
            who: n.author.to_string(),
            detail: "a note".to_owned(),
            source: Source::Said,
            ink: if kind == Some(&NoteKind::Question) {
                Ink::You
            } else {
                Ink::Fg
            },
        });
    }
    if let Some((n, at)) = pr {
        out.push(Step {
            at,
            what: format!("PR #{n} named"),
            who: String::new(),
            detail: "its holders' notes".to_owned(),
            source: Source::Said,
            ink: Ink::Fg,
        });
    }
    for (i, a) in audits.iter().enumerate() {
        out.extend(audit_steps(m, a, i + 1 == audits.len()));
    }
    if let Some(closed) = closed_at(task, events) {
        let freed: Vec<String> = links
            .iter()
            .filter(|l| l.kind == "blocks" && l.display.is_some_and(|d| d != Display::Waiting))
            .map(|l| l.other.to_string())
            .collect();
        if !freed.is_empty() {
            out.push(muster(
                closed,
                (
                    format!("unblocked {}", freed.join(", ")),
                    "the links".to_owned(),
                    Ink::Fg,
                ),
                "musterd".to_owned(),
            ));
        }
    }
    out.sort_by_key(|s| s.at);
    out
}

/// An audit's steps: its task and how it closed, and for the newest, the notes after it.
fn audit_steps(m: &Model<'_>, a: &Audit, newest: bool) -> Vec<Step> {
    let t = m.snapshot.tasks.iter().find(|t| t.id == a.task);
    let mut out = Vec::new();
    if let Some(t) = t {
        let state = match (&a.outcome, a.display) {
            (Some(o), _) => format!("closed {o}"),
            (None, d) => d.name().to_owned(),
        };
        out.push(Step {
            at: a.closed_at.unwrap_or(t.created_at),
            what: if newest {
                format!("audit {}: {state}", a.task)
            } else {
                format!("audit {}: {state} · an earlier head", a.task)
            },
            who: crate::focus::holder(t)
                .map(ToString::to_string)
                .unwrap_or_default(),
            detail: "a linked audit task".to_owned(),
            source: Source::Muster,
            ink: Ink::Fg,
        });
    }
    if newest
        && a.stale()
        && let Some(at) = a.closed_at
    {
        out.push(Step {
            at,
            what: format!(
                "{} note{} after the audit: it may not cover the merged head",
                a.after,
                if a.after == 1 { "" } else { "s" }
            ),
            who: String::new(),
            detail: "notes after its close".to_owned(),
            source: Source::Muster,
            ink: Ink::Warn,
        });
    }
    out
}

/// The task's lane: its events between its creation and its close (or `now`, as the
/// graphics draw it), its claims as bars, its lapses as dashes, and a mark for each event
/// that changes its course.
fn lane(
    task: &TaskView,
    events: &[HistoryView],
    claims: &[ClaimRow],
    lapses: &[(Timestamp, Timestamp)],
    closed_at: Option<Timestamp>,
    now: Timestamp,
) -> LaneFacts {
    let to = closed_at.unwrap_or(now);
    let mut spans: Vec<(Timestamp, Timestamp, SpanKind)> = claims
        .iter()
        .map(|c| (c.from, c.to.unwrap_or(to), SpanKind::Held))
        .collect();
    spans.extend(lapses.iter().map(|(a, b)| (*a, *b, SpanKind::Lapsed)));
    let mut marks = Vec::new();
    for e in events {
        let Some(&verb) = e.verb.known() else {
            continue;
        };
        let mark = match verb {
            EventVerb::NoteAdded => (LaneMark::Note, String::new()),
            EventVerb::Closed => (LaneMark::Closed, "closed".to_owned()),
            EventVerb::Expired => (LaneMark::Expired, "expired".to_owned()),
            EventVerb::Revived => (LaneMark::Revived, "revived".to_owned()),
            EventVerb::Blocked if blocked_on_person(e) => (LaneMark::OnYou, "on you".to_owned()),
            EventVerb::DecisionRaised if decision_of(e).is_some_and(|(_, to_you)| to_you) => {
                (LaneMark::OnYou, "asks you".to_owned())
            }
            EventVerb::StepBreached => (LaneMark::Expired, "breached".to_owned()),
            EventVerb::StepFailed => (LaneMark::Note, "sent back".to_owned()),
            EventVerb::Claimed => (LaneMark::Note, "claimed".to_owned()),
            EventVerb::Created => (LaneMark::Note, "created".to_owned()),
            _ => continue,
        };
        marks.push((e.at, mark.0, mark.1));
    }
    LaneFacts {
        from: Some(
            task.created_at
                .min(events.first().map_or(task.created_at, |e| e.at)),
        ),
        to: Some(to),
        spans,
        marks,
        events: events.len(),
    }
}

/// Whether event `e` blocks its task on a person.
fn blocked_on_person(e: &HistoryView) -> bool {
    e.after
        .as_ref()
        .and_then(|a| a.get("blocked"))
        .and_then(|b| b.get("on"))
        .and_then(|o| serde_json::from_value::<BlockedOn>(o.clone()).ok())
        == Some(BlockedOn::Person)
}

/// Your notices about task `id`: the unread page, and the one at your read position.
fn told(m: &Model<'_>, id: &TaskId) -> Vec<NoticeView> {
    let Some(you) = &m.snapshot.you else {
        return Vec::new();
    };
    let mut out: Vec<NoticeView> = Vec::new();
    if let Some(n) = you
        .last_read
        .as_ref()
        .filter(|n| n.task.as_ref() == Some(id))
    {
        out.push(n.clone());
    }
    if let Answer::Answered(page) = &you.inbox {
        out.extend(
            page.notices
                .iter()
                .filter(|n| n.task.as_ref() == Some(id))
                .cloned(),
        );
    }
    out.sort_by_key(|n| n.number);
    out
}
