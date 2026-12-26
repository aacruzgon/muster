//! The attention model (wireframe 07): which tier each of the human's notices falls in
//! and why, by a rule per notice kind (ISA-18.2's rationalization, DESIGN.md section 2),
//! and how the human's attention was spent: the funnel from events to interruptions, the
//! budget, floods grouped and chattering checks held as one.
//!
//! The tiers are the UI's own rules, computed here from what `/v1`
//! gives (DESIGN.md, section 7); nothing is pushed, held or shelved by them yet. They
//! show what reached the human and why, and what was kept back.

use std::collections::BTreeMap;

use jiff::{SignedDuration, Timestamp};
use muster_api::{CheckLevel, INBOX_UNREAD_OTHER_LABEL, InboxPage, NoticeView, TaskView};
use muster_core::{AgentId, NoticeKind, NoticeNumber, ProjectKey, Status, TaskId};

use crate::debrief::Debrief;
use crate::metrics::Scrape;
use crate::model::{Model, SEEN_WITHIN, Yours, check_name};
use crate::runs;
use crate::snapshot::Answer;
use crate::words::span;

/// The four tiers (DESIGN.md, section 2), and the UI's own screen state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tier {
    /// Pushed now: worth breaking into what the human is doing.
    Interrupt,
    /// Waits in the attention line for the human's next look.
    Queue,
    /// Shown in the strips and vitals, never asked for.
    Ambient,
    /// In the debrief only.
    Record,
    /// On the screen itself: the UI can't vouch for what it shows.
    Screen,
}

impl Tier {
    /// Its name, in capitals as the rules table writes it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Interrupt => "INTERRUPT",
            Self::Queue => "QUEUE",
            Self::Ambient => "AMBIENT",
            Self::Record => "RECORD",
            Self::Screen => "SCREEN",
        }
    }
}

/// A rule: for one kind of notice, who hears it first, when it reaches the human, what
/// they are expected to do, whether it can be shelved, and its tier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// The kind, in words.
    pub kind: &'static str,
    /// Its mark.
    pub glyph: char,
    /// Who hears it first; design, not built, unless [`Rule::routed`].
    pub first_to: &'static str,
    /// When it reaches the human. Each figure in it is built from the constant the live
    /// code uses ([`rules`]).
    pub when: String,
    /// What the human is expected to do.
    pub respond: &'static str,
    /// Whether it can be shelved, and for how long: design, shelving isn't built yet.
    pub shelve: &'static str,
    /// Its tier.
    pub tier: Tier,
    /// A kind `/v1` doesn't have yet: drawn in gray.
    pub later: bool,
}

impl Rule {
    /// Whether its `first_to` is built: a holder's own notices do go to it alone, and the
    /// UI's own rules are the UI's. Routing to an orchestrator or to both is design.
    #[must_use]
    pub fn routed(&self) -> bool {
        matches!(self.first_to, "the holder" | "UI rule")
    }
}

fn rule(
    kind: &'static str,
    glyph: char,
    first_to: &'static str,
    when: impl Into<String>,
    respond: &'static str,
    shelve: &'static str,
    tier: Tier,
) -> Rule {
    Rule {
        kind,
        glyph,
        first_to,
        when: when.into(),
        respond,
        shelve,
        tier,
        later: false,
    }
}

/// The rules, one per kind of notice `/v1` writes, the UI's own two, and the kinds that
/// come later. Every rule that reaches the human names a response; a kind with none
/// never reaches them (ISA-18.2).
///
/// What the live tiering measures is built from what it uses, [`EXPIRED_AGAIN`],
/// [`SEEN_WITHIN`] and `stale_after` ([`Model::stale_after`]), never typed again as text, and
/// a test holds each cell to it. What is design, not built, is the `first_to` routing where
/// [`Rule::routed`] is false, the `shelve` column and the delivery by tier: the tiers are
/// computed here and applied nowhere, and the kinds marked `later` are ones `/v1` doesn't
/// write yet. The inbox says so beside the table.
pub fn rules(stale_after: SignedDuration) -> Vec<Rule> {
    vec![
        rule(
            "blocked on person",
            '◆',
            "orchestrator",
            "it can't decide it (names you)",
            "answer, unblock",
            "no",
            Tier::Queue,
        ),
        rule(
            "question for you",
            '◆',
            "you",
            "at once: only you may answer",
            "decision answer",
            "no",
            Tier::Queue,
        ),
        rule(
            "run breached",
            '◆',
            "orchestrator",
            "a gate was gone around",
            "look, then close",
            "no",
            Tier::Queue,
        ),
        rule(
            "health fail",
            '●',
            "both",
            // By default a webhook's quiet hours hold it (`quiet_allow_health_fail`).
            "at once, unless quiet",
            "muster doctor",
            "1 h",
            Tier::Interrupt,
        ),
        rule(
            "health warn",
            '▲',
            "orchestrator",
            "still warn at your next look",
            "schedule",
            "yes",
            Tier::Queue,
        ),
        rule(
            "expired",
            '✕',
            "orchestrator",
            // The figure first, so a narrow column cuts the words and not the window.
            format!("twice in {}, same task", span(EXPIRED_AGAIN)),
            "look at the worker",
            "yes",
            Tier::Queue,
        ),
        rule(
            "orchestrator silent",
            '●',
            "UI rule",
            format!("{} silent with work waiting", span(SEEN_WITHIN)),
            "open its pane",
            "no",
            Tier::Interrupt,
        ),
        rule(
            "can't vouch",
            '●',
            "UI rule",
            format!("{} without an answer", span(stale_after)),
            "muster doctor",
            "no",
            Tier::Screen,
        ),
    ]
    .into_iter()
    .chain(records())
    .chain(later())
    .collect()
}

/// The kinds that never reach the human: the debrief alone has them.
fn records() -> [Rule; 3] {
    [
        rule(
            "health ok · blocked",
            '·',
            "orchestrator",
            "never: a recovery, a task's own",
            "—",
            "—",
            Tier::Record,
        ),
        rule(
            "lease_expiring etc.",
            '·',
            "the holder",
            "never: the holder's own",
            "—",
            "—",
            Tier::Record,
        ),
        rule(
            "ready/claimed/closed",
            '·',
            "orchestrator",
            "never: debrief only",
            "—",
            "—",
            Tier::Record,
        ),
    ]
}

/// The kinds `/v1` doesn't write yet, drawn in gray: design, not built.
fn later() -> [Rule; 1] {
    [Rule {
        later: true,
        ..rule(
            "no_progress · later",
            '▲',
            "orchestrator",
            "second time for a claim",
            "look",
            "yes",
            Tier::Ambient,
        )
    }]
}

/// How many interrupts an hour the human is willing to take: one per 15 minutes,
/// ISA-18.2's manageable rate for an operator being about 6 an hour.
pub const INTERRUPT_BUDGET: usize = 4;

/// The priority mix alarm management aims for (EEMUA 191): high, medium, low, in percent.
pub const MIX_TARGET: [u32; 3] = [5, 15, 80];

/// More than this many notices in [`FLOOD_WINDOW`] is a flood, shown as one item.
pub const FLOOD_OVER: usize = 10;

/// A flood's window.
pub const FLOOD_WINDOW: SignedDuration = SignedDuration::from_mins(10);

/// A check that changes level this many times in [`FLOOD_WINDOW`] chatters, and is held
/// as one item.
pub const CHATTER_AT: usize = 3;

/// An expiry is queued when the same task expired before within this long.
pub const EXPIRED_AGAIN: SignedDuration = SignedDuration::from_hours(6);

/// What a notice, or a group of them, concerns: what opening it opens. No kind of notice
/// names an agent apart from its task, whose detail opens its agent (`a`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Subject {
    /// A task.
    Task(TaskId),
    /// A doctor check, by its name in words ([`check_name`]).
    Check(String),
    /// A flood folded into one item: its notices, each on its own.
    Group,
}

/// One notice, or a group, as the inbox shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// Its number, the oldest of a group: a group is where it began, which a notice that
    /// joins it later doesn't move.
    pub number: NoticeNumber,
    /// The notices it stands for, oldest first.
    pub notices: Vec<NoticeNumber>,
    /// How far reading up to it goes: past it and every item below it, but never past a
    /// notice of an item above. A group that has some of its notices between those of the
    /// items above it is read as far as the first of theirs.
    pub through: NoticeNumber,
    /// When, the oldest of a group.
    pub at: Timestamp,
    /// The kind in words, or `group`, `chatter`.
    pub kind: String,
    /// Its mark.
    pub glyph: char,
    /// What it says.
    pub summary: String,
    /// What it concerns, so a click opens it; none for a kind that names neither.
    pub subject: Option<Subject>,
    /// Its tier, by its rule.
    pub tier: Tier,
    /// How it was delivered, or why it was held.
    pub why: String,
}

/// What the inbox screen shows, worked out once per snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct Attention {
    /// Your unread notices, as items, newest first: groups and chatter folded.
    pub items: Vec<Item>,
    /// The same with each flood's notices on their own: what `e` shows.
    pub unfolded: Vec<Item>,
    /// How many unread notices those items hold.
    pub unread: usize,
    /// Your read position.
    pub read: Option<u64>,
    /// Whether more unread notices follow the page read.
    pub more: bool,
    /// Your push target in words, or none when your notices only wait in your inbox.
    pub push: Option<String>,
    /// Interrupts in the last hour.
    pub interrupts_hour: usize,
    /// Queued items.
    pub queued: usize,
    /// The mix of your unread notices by tier: interrupt, queue, the rest.
    pub mix: [usize; 3],
    /// Floods grouped: each one's time, size and what it held.
    pub floods: Vec<Flood>,
    /// Checks held as chatter: each one's name and its changes.
    pub chatter: Vec<(String, usize)>,
    /// The funnel: events since your last look, notices to you, queued, interrupts.
    pub funnel: Funnel,
    /// Notices written to every inbox since `musterd` started, from `/metrics`.
    pub written: Option<f64>,
    /// The unread notices of the inboxes `/metrics` names, the deepest first.
    pub inboxes: Vec<(String, f64)>,
    /// The inboxes it doesn't name, past the server's series cap.
    pub unnamed: Option<Unnamed>,
    /// Whether `/metrics` says that no inbox holds an unread notice, which is not the same
    /// as saying nothing of them.
    pub none_unread: bool,
    /// The UI's own rules that hold now: the orchestrator silent with work waiting.
    pub silent: Option<String>,
    /// The interrupt per project (docs/ui/DESIGN.md, section 12), when it holds: a
    /// worker holds a claim there and the first responder is quiet while another
    /// orchestrator is live. Never together with `silent`, which needs no one live.
    pub quiet_projects: Vec<String>,
    /// Deferred tasks: scheduled to come back, with when.
    pub scheduled: Vec<(TaskId, Timestamp, String)>,
}

/// The inboxes `/metrics` sums under `agent="other"`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Unnamed {
    /// Their unread notices.
    pub unread: f64,
    /// How many there are; none from a server too old to say.
    pub inboxes: Option<usize>,
}

/// From what Muster recorded to what interrupted the human.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Funnel {
    /// Events since your last look, of the tasks read; none when the history wasn't.
    pub events: Option<usize>,
    /// Your notices since then: those unread.
    pub notices: Option<usize>,
    /// Queued for your next look.
    pub queued: usize,
    /// Interrupts.
    pub interrupts: usize,
}

impl Attention {
    /// Works out the attention model of `m`, or why it can't be.
    pub fn new(m: &Model<'_>) -> Yours<Self> {
        let Some(you) = m.snapshot.you.as_ref() else {
            return Yours::NotRead;
        };
        let page = match &you.inbox {
            Answer::Answered(page) => page,
            Answer::TooOld => return Yours::TooOld,
            Answer::Failed(why) => return Yours::Failed(why.clone()),
        };
        let tasks: BTreeMap<&TaskId, &TaskView> =
            m.snapshot.tasks.iter().map(|t| (&t.id, t)).collect();
        let notices: Vec<&NoticeView> = page.notices.iter().collect();
        let tiers: Vec<(Tier, String)> = notices
            .iter()
            .enumerate()
            .map(|(i, n)| tier_of(n, &notices[..i], &notices[i + 1..], &tasks))
            .collect();
        let hour_ago = m
            .now
            .checked_sub(SignedDuration::from_hours(1))
            .unwrap_or(m.now);
        let interrupts_hour = notices
            .iter()
            .zip(&tiers)
            .filter(|(n, (t, _))| *t == Tier::Interrupt && n.created_at >= hour_ago)
            .count();
        let mut mix = [0; 3];
        for (t, _) in &tiers {
            mix[match t {
                Tier::Interrupt => 0,
                Tier::Queue => 1,
                _ => 2,
            }] += 1;
        }
        let Items {
            folded: items,
            unfolded,
            floods,
            chatter,
        } = items(&notices, &tiers, &tasks);
        let queued = items.iter().filter(|i| i.tier == Tier::Queue).count();
        let interrupts = items.iter().filter(|i| i.tier == Tier::Interrupt).count();
        let events = match Debrief::new(m.snapshot, m.now) {
            Yours::Known(d) => Some(d.events()),
            _ => None,
        };
        let scrape = m.snapshot.metrics.as_deref().map(Scrape::parse);
        let counted = Counted::new(scrape.as_ref(), &you.agent, page);
        let mut scheduled: Vec<(TaskId, Timestamp, String)> = m
            .snapshot
            .tasks
            .iter()
            .filter(|t| t.status == Status::Open)
            .filter_map(|t| {
                t.defer_until
                    .filter(|d| *d > m.now)
                    .map(|d| (t.id.clone(), d, t.title.as_str().to_owned()))
            })
            .collect();
        scheduled.sort_by_key(|s| s.1);
        Yours::Known(Self {
            unread: notices.len(),
            items,
            unfolded,
            read: Some(page.read.get()),
            more: page.more,
            push: match m.push() {
                Yours::Known(p) => p,
                _ => None,
            },
            interrupts_hour,
            queued,
            mix,
            floods,
            chatter,
            funnel: Funnel {
                events,
                notices: Some(notices.len()),
                queued,
                interrupts,
            },
            written: scrape.as_ref().and_then(|s| s.sum("muster_notices_total")),
            inboxes: counted.inboxes,
            unnamed: counted.unnamed,
            none_unread: counted.none_unread,
            silent: silent(m),
            quiet_projects: quiet_projects(m).into_iter().map(|(_, w)| w).collect(),
            scheduled,
        })
    }
}

/// Every inbox's unread notices, from `/metrics`.
struct Counted {
    inboxes: Vec<(String, f64)>,
    unnamed: Option<Unnamed>,
    none_unread: bool,
}

impl Counted {
    /// What `scrape` counts, but for the inbox of `you`, which is as `page` has it: that was
    /// just read, or marked read, and the server counts them only once a minute.
    fn new(scrape: Option<&Scrape>, you: &AgentId, page: &InboxPage) -> Self {
        let mut inboxes = scrape
            .map(|s| s.by_label("muster_inbox_unread", "agent"))
            .unwrap_or_default();
        // `other` is no agent: it is every inbox past the server's series cap.
        let other = inboxes
            .iter()
            .position(|(agent, _)| agent == INBOX_UNREAD_OTHER_LABEL)
            .map(|i| Unnamed {
                unread: inboxes.remove(i).1,
                inboxes: scrape
                    .and_then(|s| s.sum("muster_inbox_unread_other_inboxes"))
                    // A count, so whole.
                    .and_then(|n| format!("{n:.0}").parse().ok()),
            });
        // An `other` of no inbox is how the server says that it counted and found none.
        let none = |u: &Unnamed| u.inboxes == Some(0);
        let mut none_unread = inboxes.is_empty() && other.as_ref().is_some_and(none);
        if !page.more && (none_unread || !inboxes.is_empty()) {
            let yours = f64::from(u32::try_from(page.notices.len()).unwrap_or(u32::MAX));
            let name = you.to_string();
            match inboxes.iter_mut().find(|(agent, _)| *agent == name) {
                Some((_, n)) => *n = yours,
                None if !page.notices.is_empty() => inboxes.push((name, yours)),
                None => {}
            }
        }
        none_unread &= inboxes.is_empty();
        inboxes.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        Self {
            inboxes,
            unnamed: other.filter(|u| !none(u)),
            none_unread,
        }
    }
}

/// The orchestrator silent for [`SEEN_WITHIN`] with work waiting: the UI's own interrupt
/// rule, in words, when it holds now.
pub(crate) fn silent(m: &Model<'_>) -> Option<String> {
    let Yours::Known(crew) = &m.crew else {
        return None;
    };
    let waiting = !m.needs_you.is_empty() || m.counts.ready > 0;
    let r = crew.first_responder.as_ref()?;
    (waiting && m.now.duration_since(r.last_seen) > SEEN_WITHIN).then(|| {
        format!(
            "{} silent {} with work waiting",
            r.agent,
            m.ago(r.last_seen)
        )
    })
}

/// Each project whose worker runs with no live orchestrator watching it, while another
/// is live: the case the rule above misses, since it looks at all of them at once. With
/// one orchestrator there is no other, so it never holds.
pub(crate) fn quiet_projects(m: &Model<'_>) -> Vec<(ProjectKey, String)> {
    if !m.team.orchestrators.iter().any(|o| o.member.live(m.now)) {
        return Vec::new();
    }
    m.team
        .uncovered(m.now)
        .filter_map(|(p, first)| {
            let first = &first?.member;
            let claims = p.holding.len();
            let plural = if claims == 1 { "claim" } else { "claims" };
            let words = format!(
                "{}: {} silent {}, {claims} {plural} held",
                p.key,
                first.agent,
                m.ago(first.last_seen?)
            );
            Some((p.key.clone(), words))
        })
        .collect()
}

/// Whether `notice`, a `step` one with those `after` it, is of the breach that ended `task`'s
/// run, and nobody has closed the task since. A breach is a run's last event, so its notice is
/// the task's last of a step; and none from before the report that broke the run is it, which a
/// page of the inbox that ends too soon could have last.
fn is_breach(notice: &NoticeView, after: &[&NoticeView], task: &TaskView) -> bool {
    let of_a_step = |n: &&&NoticeView| n.kind == NoticeKind::Step && n.task == notice.task;
    task.status != Status::Closed
        && runs::breached_at(task).is_some_and(|at| notice.created_at >= at)
        && !after.iter().any(|n| of_a_step(&n))
}

/// A notice's tier by its rule, and why, given the notices before and after it.
fn tier_of(
    n: &NoticeView,
    before: &[&NoticeView],
    after: &[&NoticeView],
    tasks: &BTreeMap<&TaskId, &TaskView>,
) -> (Tier, String) {
    let task = n.task.as_ref().and_then(|t| tasks.get(t));
    match n.kind.known() {
        Some(NoticeKind::Blocked) if task.is_some_and(|t| runs::blocked_on_you(t)) => {
            (Tier::Queue, "still blocked on you".to_owned())
        }
        Some(NoticeKind::Blocked) => (Tier::Record, "no longer on you".to_owned()),
        Some(NoticeKind::Decision) => {
            if task.is_some_and(|t| runs::asked_of_you(t).next().is_some()) {
                (Tier::Queue, "still open for you".to_owned())
            } else {
                (Tier::Record, "answered".to_owned())
            }
        }
        Some(NoticeKind::Step) if task.is_some_and(|t| is_breach(n, after, t)) => {
            (Tier::Queue, "its run was breached".to_owned())
        }
        Some(NoticeKind::Health) => match n.health.as_ref().map(|h| h.level) {
            Some(CheckLevel::Fail) => (Tier::Interrupt, "a health fail".to_owned()),
            Some(CheckLevel::Warn) => {
                // A warn the check has left since is a record: it cleared itself.
                let name = n.health.as_ref().map(|h| check_name(&h.check));
                let cleared = after.iter().find(|a| {
                    a.health.as_ref().map(|h| check_name(&h.check)) == name
                        && a.health.as_ref().is_some_and(|h| h.level == CheckLevel::Ok)
                });
                match cleared {
                    Some(a) => (Tier::Record, format!("cleared itself at #{}", a.number)),
                    None => (Tier::Queue, "still warn".to_owned()),
                }
            }
            _ => {
                let name = n.health.as_ref().map(|h| check_name(&h.check));
                let paired = before.iter().rev().find(|b| {
                    b.health.as_ref().map(|h| check_name(&h.check)) == name && name.is_some()
                });
                match paired {
                    Some(p) => (Tier::Record, format!("paired with #{}", p.number)),
                    None => (Tier::Record, "a recovery".to_owned()),
                }
            }
        },
        Some(NoticeKind::Expired) => {
            let again = before.iter().any(|b| {
                b.kind == NoticeKind::Expired
                    && b.task == n.task
                    && n.created_at.duration_since(b.created_at) <= EXPIRED_AGAIN
            });
            if again {
                (
                    Tier::Queue,
                    format!("expired twice in {}", span(EXPIRED_AGAIN)),
                )
            } else {
                (Tier::Ambient, "the orchestrator re-runs it".to_owned())
            }
        }
        _ => (Tier::Record, "debrief only".to_owned()),
    }
}

/// The notices as the inbox shows them, newest first: a flood folded into one group, a
/// chattering check into one item; the same with the floods' notices on their own; and
/// each flood and each chatter, for the budget.
fn items(
    notices: &[&NoticeView],
    tiers: &[(Tier, String)],
    tasks: &BTreeMap<&TaskId, &TaskView>,
) -> Items {
    let mut f = Folding {
        taken: vec![false; notices.len()],
        out: Vec::new(),
        floods: Vec::new(),
        chatter: Vec::new(),
    };
    chatter(&mut f, notices);
    let mut each = f.clone();
    floods(&mut f, notices, tiers);
    singles(&mut f, notices, tiers, tasks);
    singles(&mut each, notices, tiers, tasks);
    f.floods.sort_by_key(|f| f.0);
    Items {
        folded: f.newest_first(notices),
        unfolded: each.newest_first(notices),
        floods: f.floods,
        chatter: f.chatter,
    }
}

/// What [`items`] works out.
struct Items {
    folded: Vec<Item>,
    unfolded: Vec<Item>,
    floods: Vec<Flood>,
    chatter: Vec<(String, usize)>,
}

/// A flood: when it began, how many notices, and what they were.
pub type Flood = (Timestamp, usize, String);

/// The inbox's items as they are folded: which notices are taken, and what came of them.
#[derive(Clone)]
struct Folding {
    taken: Vec<bool>,
    out: Vec<Item>,
    floods: Vec<Flood>,
    chatter: Vec<(String, usize)>,
}

impl Folding {
    /// Takes its items, the newest first, each with how far it reads ([`Item::through`]).
    fn newest_first(&mut self, notices: &[&NoticeView]) -> Vec<Item> {
        let mut out = std::mem::take(&mut self.out);
        out.sort_by_key(|item| std::cmp::Reverse(item.number));
        // Each item is at its oldest notice, so all of those above it are newer than the
        // oldest of the one right above.
        let mut above: Option<NoticeNumber> = None;
        for item in &mut out {
            let below = notices.iter().map(|n| n.number);
            let below = below.filter(|n| above.is_none_or(|above| *n < above));
            item.through = below.max().unwrap_or(item.number);
            above = Some(item.number);
        }
        out
    }
}

/// Holds each chattering check as one item: each run of its notices in which
/// [`CHATTER_AT`] or more fall within [`FLOOD_WINDOW`] of the run's first, as floods are
/// found, so a later change of the same check neither frees the run nor joins it.
fn chatter(f: &mut Folding, notices: &[&NoticeView]) {
    let mut by_check: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, n) in notices.iter().enumerate() {
        if let Some(h) = &n.health {
            by_check.entry(check_name(&h.check)).or_default().push(i);
        }
    }
    for (name, idx) in by_check {
        let mut k = 0;
        while k < idx.len() {
            let from = notices[idx[k]].created_at;
            let run: Vec<usize> = idx[k..]
                .iter()
                .copied()
                .take_while(|&i| notices[i].created_at.duration_since(from) <= FLOOD_WINDOW)
                .collect();
            if run.len() >= CHATTER_AT {
                k += run.len();
                held(f, notices, &name, &run);
            } else {
                k += 1;
            }
        }
    }
}

/// One check's chattering run, `run`, held as one item.
fn held(f: &mut Folding, notices: &[&NoticeView], name: &str, run: &[usize]) {
    let worst = run
        .iter()
        .filter_map(|&i| notices[i].health.as_ref().map(|h| h.level))
        .max_by_key(|l| match l {
            CheckLevel::Fail => 2,
            CheckLevel::Warn => 1,
            CheckLevel::Ok => 0,
        })
        .unwrap_or(CheckLevel::Warn);
    let levels: Vec<&str> = run
        .iter()
        .filter_map(|&i| notices[i].health.as_ref())
        .map(|h| level_word(h.level))
        .collect();
    for &i in run {
        f.taken[i] = true;
    }
    f.out.push(Item {
        number: notices[run[0]].number,
        notices: run.iter().map(|&i| notices[i].number).collect(),
        through: notices[run[0]].number,
        at: notices[run[0]].created_at,
        kind: "chatter".to_owned(),
        glyph: if worst == CheckLevel::Fail {
            '●'
        } else {
            '▲'
        },
        summary: format!("{name} {} · {}×", levels.join("→"), run.len()),
        subject: Some(Subject::Check(name.to_owned())),
        tier: if worst == CheckLevel::Fail {
            Tier::Interrupt
        } else {
            Tier::Queue
        },
        why: "held as one".to_owned(),
    });
    f.chatter.push((name.to_owned(), run.len()));
}

/// Folds each flood of the notices left into one group.
fn floods(f: &mut Folding, notices: &[&NoticeView], tiers: &[(Tier, String)]) {
    // Floods: more than FLOOD_OVER of the rest within the window, from the first.
    let mut i = 0;
    while i < notices.len() {
        if f.taken[i] {
            i += 1;
            continue;
        }
        let end = (i..notices.len())
            .take_while(|&j| {
                notices[j].created_at.duration_since(notices[i].created_at) <= FLOOD_WINDOW
            })
            .last()
            .unwrap_or(i);
        let group: Vec<usize> = (i..=end).filter(|&j| !f.taken[j]).collect();
        if group.len() > FLOOD_OVER {
            let tier = group
                .iter()
                .map(|&j| tiers[j].0)
                .min()
                .unwrap_or(Tier::Record);
            let last = group[group.len() - 1];
            let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
            for &j in &group {
                *kinds.entry(kind_words(&notices[j].kind)).or_default() += 1;
            }
            let mut kinds: Vec<(String, usize)> = kinds.into_iter().collect();
            kinds.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            let kinds: Vec<String> = kinds.iter().map(|(k, n)| format!("{n} {k}")).collect();
            let summary = format!(
                "{} in {} · {}",
                crate::words::counted(group.len(), "notice"),
                crate::model::short(
                    notices[last]
                        .created_at
                        .duration_since(notices[group[0]].created_at)
                ),
                kinds.join(", ")
            );
            for &j in &group {
                f.taken[j] = true;
            }
            f.floods
                .push((notices[group[0]].created_at, group.len(), summary.clone()));
            f.out.push(Item {
                number: notices[group[0]].number,
                notices: group.iter().map(|&j| notices[j].number).collect(),
                through: notices[group[0]].number,
                at: notices[group[0]].created_at,
                kind: "group".to_owned(),
                glyph: match tier {
                    Tier::Interrupt => '●',
                    Tier::Queue => '▲',
                    _ => '·',
                },
                summary,
                subject: Some(Subject::Group),
                tier,
                why: format!(
                    "shown once for {}",
                    crate::words::counted(group.len(), "notice")
                ),
            });
            i = end + 1;
        } else {
            i += 1;
        }
    }
}

/// Each notice left, as its own item.
fn singles(
    f: &mut Folding,
    notices: &[&NoticeView],
    tiers: &[(Tier, String)],
    tasks: &BTreeMap<&TaskId, &TaskView>,
) {
    for (j, n) in notices.iter().enumerate() {
        if f.taken[j] {
            continue;
        }
        let (tier, why) = tiers[j].clone();
        let kind = kind_words(&n.kind);
        let task = n.task.as_ref().and_then(|t| tasks.get(t));
        let summary = match (&n.health, task) {
            (Some(h), _) => format!(
                "{} {}: {}",
                check_name(&h.check),
                level_word(h.level),
                h.detail
            ),
            (None, Some(t)) if n.kind == NoticeKind::Blocked => format!(
                "{} · {}",
                t.id,
                t.blocked
                    .as_ref()
                    .map_or_else(|| n.summary.clone(), |b| b.reason.clone())
            ),
            _ => n.summary.clone(),
        };
        f.out.push(Item {
            number: n.number,
            notices: vec![n.number],
            through: n.number,
            at: n.created_at,
            kind,
            glyph: glyph(n, tier),
            summary,
            subject: subject(n),
            tier,
            why,
        });
    }
}

/// What notice `n` concerns: its task, or for `health` the check.
fn subject(n: &NoticeView) -> Option<Subject> {
    let check = || Some(Subject::Check(check_name(&n.health.as_ref()?.check)));
    n.task.clone().map(Subject::Task).or_else(check)
}

/// A notice's kind in words: `lease expiring`; one this build doesn't know, by its name.
fn kind_words(kind: &muster_api::Growing<NoticeKind>) -> String {
    match kind {
        muster_api::Growing::Known(k) => k.as_str().replace('_', " "),
        muster_api::Growing::Unknown(name) => name.clone(),
    }
}

const fn level_word(level: CheckLevel) -> &'static str {
    match level {
        CheckLevel::Ok => "ok",
        CheckLevel::Warn => "warn",
        CheckLevel::Fail => "fail",
    }
}

/// A notice's mark: ◆ on you, ● interrupt, ▲ warn, ✕ expired, · a record.
fn glyph(n: &NoticeView, tier: Tier) -> char {
    match (n.kind.known(), tier) {
        (Some(NoticeKind::Blocked | NoticeKind::Decision | NoticeKind::Step), Tier::Queue) => '◆',
        (_, Tier::Interrupt) => '●',
        (Some(NoticeKind::Health), Tier::Queue) => '▲',
        (Some(NoticeKind::Expired), _) => '✕',
        _ => '·',
    }
}

#[cfg(test)]
mod tests {
    use super::{EXPIRED_AGAIN, SEEN_WITHIN, rules};
    use crate::model::STALE_AFTER;
    use crate::words::span;
    use jiff::SignedDuration;

    fn when(kind: &str) -> String {
        rules(STALE_AFTER)
            .into_iter()
            .find(|r| r.kind == kind)
            .unwrap_or_else(|| panic!("a rule for {kind}"))
            .when
    }

    /// The table is built from the constants the live tiering uses, so a changed constant
    /// can't leave its row telling the old figure.
    #[test]
    fn the_table_says_the_figures_the_live_rules_use() {
        assert_eq!(
            when("expired"),
            format!("twice in {}, same task", span(EXPIRED_AGAIN))
        );
        assert_eq!(
            when("orchestrator silent"),
            format!("{} silent with work waiting", span(SEEN_WITHIN))
        );
        assert_eq!(
            when("can't vouch"),
            format!("{} without an answer", span(STALE_AFTER))
        );
        // And today's values, so a change is a deliberate one.
        assert_eq!(when("expired"), "twice in 6 h, same task");
        assert_eq!(when("orchestrator silent"), "10 m silent with work waiting");
        assert_eq!(when("can't vouch"), "30 s without an answer");
        // The last follows `--every`.
        let slow = rules(SignedDuration::from_mins(3));
        assert!(slow.iter().any(|r| r.when == "3 m without an answer"));
    }

    /// The figures of `cell` that aren't, unit and all, one of those constants' words.
    fn strays(cell: &str) -> Vec<&str> {
        let allowed = [EXPIRED_AGAIN, SEEN_WITHIN, STALE_AFTER].map(span);
        cell.char_indices()
            .filter(|&(i, c)| {
                c.is_ascii_digit() && !cell[..i].ends_with(|p: char| p.is_ascii_digit())
            })
            .map(|(i, _)| &cell[i..])
            .filter(|tail| {
                !allowed.iter().any(|a| {
                    tail.strip_prefix(a.as_str())
                        .is_some_and(|rest| !rest.starts_with(char::is_alphanumeric))
                })
            })
            .collect()
    }

    /// Every figure in a row of a kind `/v1` writes is one of those constants': a number
    /// typed into a cell again fails here.
    #[test]
    fn no_built_row_carries_a_figure_the_code_doesnt_use() {
        assert_eq!(strays("still warn after 10 h"), ["10 h"]);
        assert_eq!(strays("10 m, then 6 hours"), ["6 hours"]);
        for r in rules(STALE_AFTER).iter().filter(|r| !r.later) {
            for cell in [r.when.as_str(), r.respond] {
                assert_eq!(strays(cell), Vec::<&str>::new(), "{}: {cell:?}", r.kind);
            }
        }
    }
}
