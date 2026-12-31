//! The debrief (wireframe 03, "since you left"): what changed while the human was away,
//! worked out from the events of each task changed since their last look
//! ([`History`]), their unread notices and the board.
//!
//! The last look is the human's read position in Muster (DESIGN.md, section 3): the time
//! of the last notice they read. Everything here is computed by fixed rules, never by a
//! model: the sentence is a template over counts, and the changes are ranked by what they
//! mean for the human (needs you, went wrong, done, new), not by time.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use jiff::{SignedDuration, Timestamp};
use muster_api::{ActorView, CheckLevel, Growing, HistoryView, NoticeView, TaskView};
use muster_core::{AgentId, EventVerb, NoticeKind, ProjectKey, Status, TaskId};

use crate::model::{Yours, check_name, pr_named};
use crate::runs::{self, blocked_on_you};
use crate::snapshot::{Answer, History, Snapshot};

/// Where "since you left" starts, and how it is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Anchor {
    /// The notice at your read position: you have read through it.
    LastRead {
        /// Its number.
        number: u64,
    },
    /// You have read no notice that is still kept: the last day instead.
    NoReadPosition,
}

/// How a lane's mark looks (wireframe 03's legend).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LaneMark {
    /// A note: a dot.
    Note,
    /// A close: a check.
    Closed,
    /// An expiry: a cross.
    Expired,
    /// A revival after a lapse: a ring.
    Revived,
    /// Blocked on a person: an indigo diamond.
    OnYou,
    /// Your last look, on your own lane: an indigo diamond.
    LastLook,
    /// A notice written to you, on your own lane: an indigo ring.
    Notice,
}

impl LaneMark {
    /// The mark as one character, for the text form.
    pub const fn glyph(self) -> char {
        match self {
            Self::Note => '•',
            Self::Closed => '✓',
            Self::Expired => '✕',
            Self::Revived | Self::Notice => '○',
            Self::OnYou | Self::LastLook => '◆',
        }
    }
}

/// A claim held over part of the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Held {
    /// When it began, or the window's start.
    pub from: Timestamp,
    /// When it ended; none while it is held.
    pub to: Option<Timestamp>,
    /// Whether this span is a lapse: the lease ran out and the holder revived it.
    pub lapsed: bool,
    /// From when what its holder wrote wasn't read, so that no note mark there says
    /// nothing; none when it all was.
    pub unread_from: Option<Timestamp>,
}

/// One agent's lane: the claims it held in the window and what happened on them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lane {
    /// The agent.
    pub agent: AgentId,
    /// Its claims, in time order.
    pub held: Vec<Held>,
    /// Its marks.
    pub marks: Vec<(Timestamp, LaneMark)>,
}

impl Lane {
    /// When the lane's first span began.
    fn first(&self) -> Option<Timestamp> {
        self.held.iter().map(|h| h.from).min()
    }
}

/// What a change means for the human: the debrief's ranking, first first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Rank {
    /// It waits on you now.
    NeedsYou,
    /// Something went wrong: a lease ran out, a check left ok.
    WentWrong,
    /// Work closed.
    Done,
    /// New work.
    New,
}

/// One ranked change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// What it means.
    pub rank: Rank,
    /// When.
    pub at: Timestamp,
    /// The task, or `health`, or `+3 tasks`.
    pub subject: String,
    /// The task it concerns, so a click opens it.
    pub task: Option<TaskId>,
    /// What happened, in words.
    pub what: String,
    /// Why it is ranked where it is, at the right: `needs you`, `handled`, `recovered`.
    pub why: String,
    /// An unread notice of yours concerns it: the indigo dot, which clears when your
    /// read position passes it.
    pub unread: bool,
    /// A check at fail: an alarm, drawn red with a ●, where a warning is an ochre ▲.
    pub alarm: bool,
}

impl Change {
    /// Its mark: ◆ needs you, ✕ expired, ● a check at fail, ▲ one at warn, ✓ closed,
    /// + new.
    pub fn glyph(&self) -> char {
        match self.rank {
            Rank::NeedsYou => '◆',
            Rank::WentWrong if self.subject == "health" && self.alarm => '●',
            Rank::WentWrong if self.subject == "health" => '▲',
            Rank::WentWrong => '✕',
            Rank::Done => '✓',
            Rank::New => '+',
        }
    }
}

/// A count before and after: the board as of your last look, and now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThenNow {
    /// The count's name.
    pub name: &'static str,
    /// As of your last look.
    pub then: usize,
    /// Now.
    pub now: usize,
}

/// A project's closed work, before and after.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    /// The project.
    pub project: ProjectKey,
    /// Closed as of your last look.
    pub then: usize,
    /// Closed now.
    pub now: usize,
    /// Its tasks now.
    pub total: usize,
}

/// The debrief, worked out once per snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct Debrief {
    /// Where it starts.
    pub since: Timestamp,
    /// How that is known.
    pub anchor: Anchor,
    /// The sentence that opens it.
    pub sentence: String,
    /// Every event since, of the tasks read: each one's time, for the density.
    pub times: Vec<Timestamp>,
    /// Your notices since, unread; none when the inbox wasn't read.
    pub notices: Option<usize>,
    /// One lane per agent that held a claim, the first to claim first.
    pub lanes: Vec<Lane>,
    /// Your own lane: the notices written to you.
    pub you: Vec<(Timestamp, Rank)>,
    /// Health: each check's time away from ok, from your health notices.
    pub health: Vec<(Timestamp, Option<Timestamp>, CheckLevel)>,
    /// The changes, ranked.
    pub ranked: Vec<Change>,
    /// What else happened, folded: each kind of event and how many.
    pub folded: Vec<(&'static str, usize)>,
    /// The board then and now.
    pub then_now: Vec<ThenNow>,
    /// Each project's closed work then and now.
    pub progress: Vec<Progress>,
    /// Tasks that changed but whose events weren't read ([`crate::snapshot::HISTORY_TASKS`]).
    pub not_read: usize,
}

/// A check whose notice says it went back to ok within this long of leaving it reads
/// as recovered.
const RECOVERED_WITHIN: SignedDuration = SignedDuration::from_hours(24);

impl Debrief {
    /// The debrief of `snapshot` as of `now`, or why there is none yet.
    pub fn new(snapshot: &Snapshot, now: Timestamp) -> Yours<Self> {
        let history = match &snapshot.history {
            None => return Yours::NotRead,
            Some(Answer::TooOld) => return Yours::TooOld,
            Some(Answer::Failed(why)) => return Yours::Failed(why.clone()),
            Some(Answer::Answered(h)) => h,
        };
        Yours::Known(Self::of(snapshot, history, now))
    }

    fn of(snapshot: &Snapshot, history: &History, now: Timestamp) -> Self {
        let since = history.since;
        let you = snapshot.you.as_ref();
        let anchor = you
            .and_then(|y| y.last_read.as_ref())
            .filter(|n| n.created_at == since)
            .map_or(Anchor::NoReadPosition, |n| Anchor::LastRead {
                number: n.number.get(),
            });
        let notices: Option<Vec<&NoticeView>> = you.and_then(|y| match &y.inbox {
            Answer::Answered(page) => Some(page.notices.iter().collect()),
            _ => None,
        });
        let unread_tasks: BTreeSet<&TaskId> = notices
            .iter()
            .flatten()
            .filter_map(|n| n.task.as_ref())
            .collect();
        let tasks: BTreeMap<&TaskId, &TaskView> =
            snapshot.tasks.iter().map(|t| (&t.id, t)).collect();

        let mut times = Vec::new();
        let mut folded: BTreeMap<&'static str, usize> = BTreeMap::new();
        for e in history.tasks.iter().flat_map(|t| &t.events) {
            if e.at >= since && e.at <= now {
                times.push(e.at);
                if let Some(word) = noise(&e.verb) {
                    *folded.entry(word).or_default() += 1;
                }
            }
        }
        times.sort();

        let lanes = lanes(snapshot, history, since, now);
        let mut ranked = ranked(history, &tasks, since, &unread_tasks);
        let health = health(notices.as_deref().unwrap_or_default(), &mut ranked);
        ranked.sort_by(|a, b| a.rank.cmp(&b.rank).then(b.at.cmp(&a.at)));
        let you_marks = notices
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|n| (n.created_at, notice_rank(n, &tasks)))
            .collect();
        let (then_now, progress) = then_now(snapshot, history, &lanes, since);
        let sentence = sentence(&ranked, &health);
        let mut folded: Vec<(&'static str, usize)> = folded.into_iter().collect();
        folded.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        Self {
            since,
            anchor,
            sentence,
            times,
            notices: notices.as_ref().map(Vec::len),
            lanes,
            you: you_marks,
            health,
            ranked,
            folded,
            then_now,
            progress,
            not_read: history.not_read,
        }
    }

    /// How many events were read since the last look.
    pub fn events(&self) -> usize {
        self.times.len()
    }

    /// The events folded into one line: everything not ranked.
    pub fn folded_total(&self) -> usize {
        self.folded.iter().map(|(_, n)| n).sum()
    }
}

/// The word a routine event is folded under, or none for what is ranked on its own.
fn noise(verb: &Growing<EventVerb>) -> Option<&'static str> {
    match verb.known() {
        Some(EventVerb::NoteAdded) => Some("notes"),
        Some(EventVerb::Claimed | EventVerb::Released | EventVerb::Revived) => {
            Some("claims and releases")
        }
        Some(EventVerb::Edited) => Some("edits"),
        Some(EventVerb::Linked | EventVerb::Unlinked) => Some("links"),
        Some(EventVerb::Placed) => Some("moves"),
        Some(EventVerb::Deferred) => Some("deferrals"),
        Some(EventVerb::Unblocked | EventVerb::Reopened) => Some("unblocks and reopens"),
        Some(EventVerb::Blocked) => Some("blocks"),
        Some(EventVerb::DecisionRaised | EventVerb::DecisionAnswered) => Some("questions"),
        Some(
            EventVerb::Created | EventVerb::Closed | EventVerb::Expired | EventVerb::StepBreached,
        ) => None,
        Some(verb) if verb.records_run() => Some("steps"),
        Some(_) | None => Some("other"),
    }
}

fn actor(e: &HistoryView) -> Option<&AgentId> {
    match &e.actor {
        ActorView::Agent(id) => Some(id),
        ActorView::System(_) => None,
    }
}

/// Whether an event's `after` blocks the task on a person.
fn blocks_on_person(e: &HistoryView) -> bool {
    e.after
        .as_ref()
        .and_then(|a| a.get("blocked"))
        .and_then(|b| b.get("on"))
        .and_then(serde_json::Value::as_str)
        == Some("person")
}

/// The lanes: one per agent that held a claim in the window. A claim's span runs from
/// its `claimed` (or `revived`) event, or the window's start, to the event that ended it,
/// or now while it is held; an expiry the holder then revived leaves a lapse between.
fn lanes(snapshot: &Snapshot, history: &History, since: Timestamp, now: Timestamp) -> Vec<Lane> {
    let mut lanes: BTreeMap<AgentId, Lane> = BTreeMap::new();
    let read: BTreeSet<&TaskId> = history.tasks.iter().map(|t| &t.task).collect();
    for t in &history.tasks {
        // The holder, and since when, as the task's events go; and the last expiry, so a
        // revival draws the lapse.
        let mut holder: Option<(AgentId, Timestamp)> = None;
        let mut expired: Option<(AgentId, Timestamp)> = None;
        for e in &t.events {
            let at = e.at.max(since);
            let verb = e.verb.known().copied();
            if matches!(
                verb,
                Some(
                    EventVerb::Claimed
                        | EventVerb::Expired
                        | EventVerb::Closed
                        | EventVerb::Released
                        | EventVerb::Blocked
                )
            ) && let Some((agent, from)) = holder.take()
            {
                if verb == Some(EventVerb::Expired) {
                    expired = Some((agent.clone(), e.at));
                }
                if e.at >= since {
                    let lane = lane_of(&mut lanes, &agent);
                    lane.held.push(Held {
                        from,
                        to: Some(e.at),
                        lapsed: false,
                        unread_from: None,
                    });
                    let mark = match verb {
                        Some(EventVerb::Expired) => Some(LaneMark::Expired),
                        Some(EventVerb::Closed) => Some(LaneMark::Closed),
                        Some(EventVerb::Blocked) if blocks_on_person(e) => Some(LaneMark::OnYou),
                        _ => None,
                    };
                    if let Some(mark) = mark {
                        lane.marks.push((e.at, mark));
                    }
                }
            }
            match verb {
                Some(EventVerb::Claimed) => holder = actor(e).map(|a| (a.clone(), at)),
                Some(EventVerb::Revived) => {
                    let Some(agent) = actor(e) else { continue };
                    if let Some((was, from)) = expired.take()
                        && was == *agent
                        && e.at >= since
                    {
                        let lane = lane_of(&mut lanes, agent);
                        lane.held.push(Held {
                            from: from.max(since),
                            to: Some(e.at),
                            lapsed: true,
                            unread_from: None,
                        });
                        lane.marks.push((e.at, LaneMark::Revived));
                    }
                    holder = Some((agent.clone(), at));
                }
                Some(EventVerb::NoteAdded) => {
                    if let Some(a) = actor(e)
                        && e.at >= since
                        && holder.as_ref().is_some_and(|(h, _)| h == a)
                    {
                        lane_of(&mut lanes, a).marks.push((e.at, LaneMark::Note));
                    }
                }
                _ => {}
            }
        }
        if let Some((agent, from)) = holder {
            lane_of(&mut lanes, &agent).held.push(Held {
                from,
                to: None,
                lapsed: false,
                // Events from an earlier poll end where it read them.
                unread_from: t.as_of.map(|at| at.max(from)),
            });
        }
    }
    held_through(&mut lanes, snapshot, &read, since, now);
    let mut out: Vec<Lane> = lanes.into_values().filter(|l| !l.held.is_empty()).collect();
    for l in &mut out {
        l.held.sort_by_key(|h| h.from);
        l.marks.sort_by_key(|m| m.0);
    }
    out.sort_by(|a, b| a.first().cmp(&b.first()).then(a.agent.cmp(&b.agent)));
    out
}

/// The claims held through the window with no event in it: their tasks weren't read,
/// since a renewal writes no event, but they are held all the same.
fn held_through(
    lanes: &mut BTreeMap<AgentId, Lane>,
    snapshot: &Snapshot,
    read: &BTreeSet<&TaskId>,
    since: Timestamp,
    now: Timestamp,
) {
    for t in &snapshot.tasks {
        let Some(c) = t.claim.as_ref().filter(|_| !read.contains(&t.id)) else {
            continue;
        };
        let lane = lane_of(lanes, &c.agent);
        let from = c.claimed_at.max(since);
        let notes = snapshot
            .details
            .iter()
            .find(|d| d.task.id == t.id)
            .and_then(|d| d.notes.as_deref());
        lane.held.push(Held {
            from,
            to: None,
            lapsed: false,
            unread_from: notes_unread_from(snapshot, t, notes.is_some(), since)
                .map(|at| at.max(from)),
        });
        for n in notes.into_iter().flatten() {
            if n.created_at >= since && n.created_at <= now && n.author == c.agent {
                lane.marks.push((n.created_at, LaneMark::Note));
            }
        }
    }
}

/// From when the notes on `t`, a task whose events this window didn't read, are
/// unknown: the window's start when the poll has none, the earlier poll's read when they
/// are its and the task changed after; none when they are all there, or it didn't change.
fn notes_unread_from(
    snapshot: &Snapshot,
    t: &TaskView,
    read: bool,
    since: Timestamp,
) -> Option<Timestamp> {
    if t.updated_at < since {
        return None;
    }
    if !read {
        return Some(since);
    }
    match snapshot.busy_notes.get(&t.id)? {
        Some(read_at) => (t.updated_at > *read_at).then_some(*read_at),
        None => Some(since),
    }
}

fn lane_of<'a>(lanes: &'a mut BTreeMap<AgentId, Lane>, agent: &AgentId) -> &'a mut Lane {
    lanes.entry(agent.clone()).or_insert_with(|| Lane {
        agent: agent.clone(),
        held: Vec::new(),
        marks: Vec::new(),
    })
}

/// The changes worth a line of their own: blocks on you, expiries, closes and new
/// tasks, the newest of each first.
fn ranked(
    history: &History,
    tasks: &BTreeMap<&TaskId, &TaskView>,
    since: Timestamp,
    unread: &BTreeSet<&TaskId>,
) -> Vec<Change> {
    let mut out = Vec::new();
    let mut created: Vec<(Timestamp, &TaskId)> = Vec::new();
    for t in &history.tasks {
        let Some(task) = tasks.get(&t.task) else {
            continue;
        };
        let after: Vec<&HistoryView> = t.events.iter().filter(|e| e.at >= since).collect();
        let change = |rank, at, what: String, why: &str| Change {
            rank,
            at,
            subject: t.task.to_string(),
            task: Some(t.task.clone()),
            what,
            why: why.to_owned(),
            unread: unread.contains(&t.task),
            alarm: false,
        };
        for (i, e) in after.iter().enumerate() {
            match e.verb.known() {
                Some(EventVerb::Created) => created.push((e.at, &t.task)),
                Some(EventVerb::Blocked) if blocks_on_person(e) && blocked_on_you(task) => {
                    let reason = task.blocked.as_ref().map_or("", |b| b.reason.as_str());
                    out.push(change(
                        Rank::NeedsYou,
                        e.at,
                        format!("now blocked on you: {reason}"),
                        "needs you",
                    ));
                }
                // One line a task, however many questions it has, as the overview has one card.
                Some(EventVerb::DecisionRaised) if asks_you(task, after[..i].iter(), e) => {
                    let question = runs::asked_of_you(task).next();
                    let question = question.map_or("", |q| q.question.as_str());
                    out.push(change(
                        Rank::NeedsYou,
                        e.at,
                        format!("now asks you: {question}"),
                        "needs you",
                    ));
                }
                Some(EventVerb::StepBreached) => out.push(Change {
                    alarm: true,
                    ..change(
                        Rank::WentWrong,
                        e.at,
                        "its run was breached: a gate was gone around".to_owned(),
                        "breached",
                    )
                }),
                Some(EventVerb::Expired) => {
                    let rerun = after[i + 1..].iter().find(|l| {
                        matches!(
                            l.verb.known(),
                            Some(EventVerb::Claimed | EventVerb::Revived)
                        )
                    });
                    let (what, why) = match rerun {
                        Some(r) => (
                            format!(
                                "lease expired → re-run {} later",
                                crate::model::short(r.at.duration_since(e.at))
                            ),
                            "handled",
                        ),
                        None => ("lease expired; not claimed since".to_owned(), "expired"),
                    };
                    out.push(change(Rank::WentWrong, e.at, what, why));
                }
                Some(EventVerb::Closed) => {
                    let pr = task.report.as_deref().and_then(pr_named);
                    let mut what = format!("closed: {}", task.title.as_str());
                    if let Some(pr) = pr {
                        let _ = write!(what, " · PR #{pr}");
                    }
                    let why = if pr.is_some() {
                        "evidence named"
                    } else {
                        "done"
                    };
                    out.push(change(Rank::Done, e.at, what, why));
                }
                _ => {}
            }
        }
    }
    if !created.is_empty() {
        created.sort();
        let at = created.last().map_or(since, |c| c.0);
        let names: Vec<String> = created.iter().map(|(_, id)| id.to_string()).collect();
        out.push(Change {
            rank: Rank::New,
            at,
            subject: format!("+{}", crate::words::counted(created.len(), "task")),
            task: None,
            what: format!("created: {}", names.join(", ")),
            why: "check scope".to_owned(),
            unread: created.iter().any(|(_, id)| unread.contains(id)),
            alarm: false,
        });
    }
    out
}

/// Whether `e` is the first event since your last look, after those `before` it, that raised a
/// question for you still open on `task`.
fn asks_you<'e>(
    task: &TaskView,
    mut before: impl Iterator<Item = &'e &'e HistoryView>,
    e: &HistoryView,
) -> bool {
    let raises = |e: &HistoryView| {
        let n = e
            .after
            .as_ref()
            .and_then(|a| a.get("decision")?.get("n")?.as_u64());
        e.verb.known() == Some(&EventVerb::DecisionRaised)
            && runs::asked_of_you(task).any(|q| Some(u64::from(q.n)) == n)
    };
    raises(e) && !before.any(|b| raises(b))
}

/// Your health notices: each check's spans away from ok, and a ranked line for each
/// change of level, `recovered` when the check later went back to ok.
fn health(
    notices: &[&NoticeView],
    ranked: &mut Vec<Change>,
) -> Vec<(Timestamp, Option<Timestamp>, CheckLevel)> {
    let mut spans = Vec::new();
    let mut open: BTreeMap<String, (Timestamp, CheckLevel)> = BTreeMap::new();
    let health: Vec<&NoticeView> = notices
        .iter()
        .copied()
        .filter(|n| n.kind == NoticeKind::Health)
        .collect();
    for (i, n) in health.iter().enumerate() {
        let Some(h) = &n.health else { continue };
        let name = check_name(&h.check);
        if let Some((from, level)) = open.remove(&name) {
            spans.push((from, Some(n.created_at), level));
        }
        if h.level == CheckLevel::Ok {
            continue;
        }
        open.insert(name.clone(), (n.created_at, h.level));
        let back = health[i + 1..].iter().find(|later| {
            later
                .health
                .as_ref()
                .is_some_and(|l| check_name(&l.check) == name && l.level == CheckLevel::Ok)
                && later.created_at.duration_since(n.created_at) <= RECOVERED_WITHIN
        });
        let level = if h.level == CheckLevel::Fail {
            "fail"
        } else {
            "warn"
        };
        ranked.push(Change {
            rank: Rank::WentWrong,
            at: n.created_at,
            subject: "health".to_owned(),
            task: None,
            what: match back {
                Some(b) => format!(
                    "{name} {level}: {}; ok again {} later",
                    h.detail,
                    crate::model::short(b.created_at.duration_since(n.created_at))
                ),
                None => format!("{name} {level}: {}", h.detail),
            },
            why: if back.is_some() {
                "recovered"
            } else {
                "not ok"
            }
            .to_owned(),
            unread: true,
            alarm: h.level == CheckLevel::Fail,
        });
    }
    spans.extend(open.into_values().map(|(from, level)| (from, None, level)));
    spans.sort_by_key(|s| s.0);
    spans
}

/// A notice's rank on your own lane.
fn notice_rank(n: &NoticeView, tasks: &BTreeMap<&TaskId, &TaskView>) -> Rank {
    match n.kind.known() {
        Some(NoticeKind::Blocked)
            if n.task
                .as_ref()
                .and_then(|t| tasks.get(t))
                .is_some_and(|t| blocked_on_you(t)) =>
        {
            Rank::NeedsYou
        }
        Some(NoticeKind::Decision)
            if n.task
                .as_ref()
                .and_then(|t| tasks.get(t))
                .is_some_and(|t| runs::asked_of_you(t).next().is_some()) =>
        {
            Rank::NeedsYou
        }
        Some(NoticeKind::Expired | NoticeKind::Health | NoticeKind::TakenBack) => Rank::WentWrong,
        Some(NoticeKind::Closed) => Rank::Done,
        _ => Rank::New,
    }
}

/// The opening sentence, by a fixed template over the ranked changes.
fn sentence(ranked: &[Change], health: &[(Timestamp, Option<Timestamp>, CheckLevel)]) -> String {
    let n = |rank: Rank| ranked.iter().filter(|c| c.rank == rank).count();
    let closed = n(Rank::Done);
    let evidence = ranked
        .iter()
        .filter(|c| c.rank == Rank::Done && c.why == "evidence named")
        .count();
    let on_you = n(Rank::NeedsYou);
    let expired: Vec<&Change> = ranked
        .iter()
        .filter(|c| c.rank == Rank::WentWrong && c.subject != "health")
        .collect();
    let rerun = expired.iter().filter(|c| c.why == "handled").count();
    let mut parts = Vec::new();
    if closed > 0 {
        parts.push(if evidence > 0 {
            format!("{closed} closed ({evidence} naming a PR)")
        } else {
            format!("{closed} closed")
        });
    }
    if on_you > 0 {
        let verb = if on_you == 1 { "waits" } else { "wait" };
        parts.push(format!("{on_you} now {verb} on you"));
    }
    match (expired.len(), rerun) {
        (0, _) => {}
        (1, 1) => parts.push("1 lease expired and was re-run".to_owned()),
        (1, _) => parts.push("1 lease expired".to_owned()),
        (e, r) => parts.push(format!("{e} leases expired, {r} re-run")),
    }
    let mut text = if parts.is_empty() {
        "Nothing closed, expired or came to you".to_owned()
    } else {
        parts.join(", ")
    };
    if !health.is_empty() {
        let recovered = health.iter().all(|(_, to, _)| to.is_some());
        let times = health.len();
        let warned = if times == 1 {
            "once".to_owned()
        } else {
            format!("{times} times")
        };
        let _ = write!(
            text,
            "; health left ok {warned}{}",
            if recovered {
                " and recovered"
            } else {
                ", not yet recovered"
            }
        );
    }
    text.push('.');
    text
}

/// The board as of your last look and now, by stored status, and each project's closed
/// work. A task's status then is the `before` of its first event since, or none when
/// it was created since; a task with no event since stands as it is now.
fn then_now(
    snapshot: &Snapshot,
    history: &History,
    lanes: &[Lane],
    since: Timestamp,
) -> (Vec<ThenNow>, Vec<Progress>) {
    let events: BTreeMap<&TaskId, &[HistoryView]> = history
        .tasks
        .iter()
        .map(|t| (&t.task, t.events.as_slice()))
        .collect();
    let mut then: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut now: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut progress: BTreeMap<&ProjectKey, (usize, usize, usize)> = BTreeMap::new();
    for t in &snapshot.tasks {
        let current = bucket(t.status.known().copied(), blocked_on_you(t));
        *now.entry(current).or_default() += 1;
        // The first event since that created the task or changed its status says what it
        // was then; a note or an edit changes neither.
        let first = events.get(&t.id).and_then(|e| {
            e.iter()
                .filter(|e| e.at >= since)
                .find(|e| e.verb.known() == Some(&EventVerb::Created) || was_bucket(e).is_some())
        });
        let was = match first {
            Some(e) if e.verb.known() == Some(&EventVerb::Created) => None,
            Some(e) => was_bucket(e),
            None => Some(current),
        };
        if let Some(was) = was {
            *then.entry(was).or_default() += 1;
        }
        let p = progress.entry(&t.id.project).or_default();
        p.0 += usize::from(was == Some("closed"));
        p.1 += usize::from(current == "closed");
        p.2 += 1;
    }
    let holders_now: BTreeSet<&AgentId> = snapshot
        .tasks
        .iter()
        .filter_map(|t| t.claim.as_ref().map(|c| &c.agent))
        .collect();
    let holders_then = lanes
        .iter()
        .filter(|l| {
            l.held
                .iter()
                .any(|h| !h.lapsed && h.from <= since && h.to.is_none_or(|to| to > since))
        })
        .count();
    let get = |m: &BTreeMap<&'static str, usize>, k| m.get(k).copied().unwrap_or(0);
    let mut rows: Vec<ThenNow> = ["open", "claimed", "blocked", "on you", "closed"]
        .into_iter()
        .map(|name| ThenNow {
            name,
            then: get(&then, name),
            now: get(&now, name),
        })
        .collect();
    rows.push(ThenNow {
        name: "agents",
        then: holders_then,
        now: holders_now.len(),
    });
    let progress = progress
        .into_iter()
        .filter(|(_, (then, now, _))| now > then)
        .map(|(project, (then, now, total))| Progress {
            project: project.clone(),
            then,
            now,
            total,
        })
        .collect();
    (rows, progress)
}

/// The count a stored status goes under.
fn bucket(status: Option<Status>, on_you: bool) -> &'static str {
    match status {
        Some(Status::Open) => "open",
        Some(Status::InProgress) => "claimed",
        Some(Status::Blocked) if on_you => "on you",
        Some(Status::Blocked) => "blocked",
        Some(Status::Closed) => "closed",
        None => "other",
    }
}

/// The count a task went under before `e`, from its `before`.
fn was_bucket(e: &HistoryView) -> Option<&'static str> {
    let before = e.before.as_ref()?;
    let status = before.get("status")?.as_str()?;
    let status: Status =
        serde_json::from_value(serde_json::Value::String(status.to_owned())).ok()?;
    let person = before
        .get("blocked")
        .and_then(|b| b.get("on"))
        .and_then(serde_json::Value::as_str)
        == Some("person");
    Some(bucket(Some(status), person))
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;

    use super::{Change, Rank, sentence};

    #[test]
    fn the_verb_agrees_with_how_many_now_wait_on_you() {
        let waiting = Change {
            rank: Rank::NeedsYou,
            at: Timestamp::UNIX_EPOCH,
            subject: "uwb-1".to_owned(),
            task: None,
            what: "now blocked on you: a choice".to_owned(),
            why: "needs you".to_owned(),
            unread: true,
            alarm: false,
        };
        for (n, want) in [
            (1, "1 now waits on you"),
            (2, "2 now wait on you"),
            (3, "3 now wait on you"),
        ] {
            let said = sentence(&vec![waiting.clone(); n], &[]);
            assert!(said.starts_with(want), "{said}");
        }
    }
}
