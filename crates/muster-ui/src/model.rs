//! What the screens show, worked out from a snapshot and a moment: the display
//! statuses a supervisor reasons with (docs/ui/DESIGN.md, section 3), what needs the
//! human, the agents' strips, the horizon, the board, the checks and the vitals.
//! Everything here is derived from the API's answers; what the API can't give yet is
//! absent, and the screens say so.

use std::collections::{BTreeMap, BTreeSet};

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use muster_api::{
    AgentView, CheckLevel, ClaimView, DecisionView, DoctorCheck, Growing, LinkView,
    MachineSampleView, NoteView, TaskDetail, TaskView,
};
use muster_core::doctor::CLOCK_SKEW_TOLERANCE;
use muster_core::{
    Agent, AgentId, AgentKind, BlockedOn, LeasePolicy, LinkKind, Machine, MachineSample,
    MachineState, NoteKind, Outcome, ProjectKey, Status, Strain, TaskId, TaskKind, assess_machine,
};

use crate::graphic::{Axis, Graphic, Tone};
use crate::metrics::Scrape;
use crate::runs::{self, At};
use crate::snapshot::{Answer, MACHINES_SINCE, Snapshot, VitalSample};

/// How old an answer may be before the UI stops vouching for it (DESIGN.md, P2), polling as
/// often as it does by default. Polled less often, see [`stale_after`].
pub const STALE_AFTER: SignedDuration = SignedDuration::from_secs(30);

/// How many polls may bring no answer before the UI stops vouching.
const STALE_POLLS: i32 = 3;

/// How old an answer may be before the UI stops vouching for it when it polls each `every`:
/// [`STALE_AFTER`], or three polls where that is longer, so that a slow poll isn't taken for
/// a server that has gone.
#[must_use]
pub fn stale_after(every: SignedDuration) -> SignedDuration {
    STALE_AFTER.max(every.saturating_mul(STALE_POLLS))
}

/// The server's default lease (`--lease 15m`), assumed of a claim whose own isn't said.
pub const LEASE: SignedDuration = LeasePolicy::DEFAULT_LEASE;

/// How long a claim may go without a note before its strip is tinted as quiet.
pub const QUIET_AFTER: SignedDuration = SignedDuration::from_mins(30);

/// How long a run may sit at one step before the horizon has it: as long as a holder may wait
/// after its report.
pub const STEP_AT_MOST: SignedDuration = WAITING_AT_MOST;

/// How long a holder may wait after its report before the wait is news: past it, with
/// no new note, its strip is quiet again (`waiting 4h+`), the ochre edge and all.
pub const WAITING_AT_MOST: SignedDuration = SignedDuration::from_hours(4);

/// A lease closer than this to its end is news, on the horizon and as a warn ring, where the
/// server doesn't say when it warns the holder ([`Model::lease_warn`]): its default
/// `warn_before`.
pub const LEASE_WARN: SignedDuration = LeasePolicy::DEFAULT_WARN_BEFORE;

/// How far ahead the horizon looks.
pub const HORIZON: SignedDuration = SignedDuration::from_hours(3);

/// How far back "recorded" looks.
pub const RECENT: SignedDuration = SignedDuration::from_hours(2);

/// How far back a tall pane's "recorded" may look, past [`RECENT`].
pub const EARLIER: SignedDuration = SignedDuration::from_hours(24);

/// The states a supervisor reasons with, each derived from the record (DESIGN.md,
/// section 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Display {
    /// Closed.
    Closed,
    /// Claimed and in progress.
    Claimed,
    /// Ready: the server's readiness rule.
    Ready,
    /// Open with an open blocker.
    Waiting,
    /// Open with a deferral in the future.
    Deferred,
    /// Blocked on a task or something external.
    Blocked,
    /// Blocked on a person, or its run waits at a `decision` step for your answer: waits on
    /// the human.
    OnYou,
}

impl Display {
    /// The status's shape, so it reads in grayscale and as text (P3).
    pub const fn glyph(self) -> char {
        match self {
            Self::Ready => '○',
            Self::Waiting => '◌',
            Self::Claimed => '◑',
            Self::OnYou => '◆',
            Self::Blocked => '■',
            Self::Deferred => '◷',
            Self::Closed => '✓',
        }
    }

    /// Its name in the legend.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Waiting => "waiting",
            Self::Claimed => "claimed",
            Self::OnYou => "on you",
            Self::Blocked => "blocked",
            Self::Deferred => "deferred",
            Self::Closed => "closed",
        }
    }
}

/// Whether the UI can vouch for what it shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Freshness {
    /// The last read succeeded, this long ago.
    Live {
        /// The answer's age.
        age: SignedDuration,
    },
    /// The last read failed, or is too old to vouch for.
    CannotVouch {
        /// When every read last succeeded.
        last_good: Option<Timestamp>,
        /// What went wrong, in words.
        why: String,
    },
}

/// A task's block on you.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    /// The agent that held the task last. Not who blocked it: anyone may block an open task, and
    /// an orchestrator one that another holds.
    pub last_held_by: Option<AgentId>,
    /// Its reason, in the agent's words.
    pub reason: String,
    /// Since when.
    pub since: Timestamp,
}

/// A task waiting on the human: one item however many questions it has, as the status pane has
/// one record for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeedsYou {
    /// The task.
    pub id: TaskId,
    /// Its title.
    pub title: String,
    /// What is asked, in the agent's words: its oldest question for you, else the block's
    /// reason. A block beside a question is most often the worker that waits for its answer.
    pub question: String,
    /// Its open questions for you, the oldest first; none when it is only blocked.
    pub questions: Vec<DecisionView>,
    /// Its block, when it is blocked on a person.
    pub block: Option<Block>,
    /// The `decision` step its run waits at for your answer, if it is at one.
    pub step: Option<At>,
    /// Who asked its first question; none for a block, since a task doesn't say who blocked it.
    pub asked_by: Option<AgentId>,
    /// Since when: its oldest question, or the block.
    pub since: Timestamp,
    /// The open tasks it blocks; none when its links were never read, which says
    /// nothing about what it holds ([`Model::holding_words`]).
    pub holding: Option<Vec<TaskId>>,
}

impl NeedsYou {
    /// What `task` asks of you, if anything, by the status pane's rule: a block on a person or an
    /// open question for you, on whatever task.
    fn of(snapshot: &Snapshot, task: &TaskView, holding: Option<Vec<TaskId>>) -> Option<Self> {
        let questions: Vec<DecisionView> = runs::asked_of_you(task).cloned().collect();
        let block = task.blocked.as_ref().filter(|_| runs::blocked_on_you(task));
        let block = block.map(|b| Block {
            last_held_by: task.last_claim.as_ref().map(|c| c.agent.clone()),
            reason: b.reason.clone(),
            since: b.since,
        });
        let since = questions
            .iter()
            .map(|q| q.at)
            .chain(block.as_ref().map(|b| b.since))
            .min()?;
        let first = questions.first();
        Some(Self {
            id: task.id.clone(),
            title: task.title.as_str().to_owned(),
            question: first.map_or_else(
                || block.as_ref().map(|b| b.reason.clone()).unwrap_or_default(),
                |q| q.question.clone(),
            ),
            asked_by: first.map(|q| q.by.clone()),
            block,
            step: runs::asks_at(snapshot, task),
            questions,
            since,
            holding,
        })
    }

    /// The question on one line, with how many there are when there are more:
    /// `(2 questions) Merge now?`.
    pub fn asked(&self) -> String {
        let question = crate::markdown::flat(&self.question);
        match self.questions.len() {
            0 | 1 => question,
            n => format!("({n} questions) {question}"),
        }
    }
}

/// One agent's flight strip: its claim and what it has said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Strip {
    /// The holder.
    pub agent: AgentId,
    /// The task.
    pub task: TaskId,
    /// Its title.
    pub title: String,
    /// When the claim began.
    pub claimed_at: Timestamp,
    /// When the lease ends unless renewed.
    pub lease_until: Timestamp,
    /// How long the lease is: a full ring.
    pub lease: LeaseLength,
    /// The task's notes since the claim began, oldest first.
    pub notes: Vec<NoteView>,
    /// Up to when its notes were read: this view's now, or the earlier poll the ones
    /// shown are from; none when they were never read. Past it, nothing is known of
    /// what the holder wrote, so no silence is counted.
    pub seen_until: Option<Timestamp>,
    /// What needs a look, if anything.
    pub attention: Attention,
    /// Since when the holder waits, and on what, when its newest note is a report.
    pub waiting: Option<Waiting>,
    /// Where the task's run waits, when that is for something other than its holder's work: then
    /// nothing is expected of the holder, and its silence isn't news.
    pub gate: Option<At>,
    /// Whether its newest note is newer than the human last read it (the UI's own
    /// read positions, [`Model::mark_unread`]).
    pub unread: bool,
}

/// How long a claim's lease is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseLength {
    /// The length.
    pub length: SignedDuration,
    /// The server didn't say it (an older one, or a claim from before it recorded it), so
    /// it is taken to be the default, [`LEASE`].
    pub assumed: bool,
}

impl LeaseLength {
    /// `claim`'s.
    #[must_use]
    pub fn of(claim: &ClaimView) -> Self {
        claim.lease.map_or(
            Self {
                length: LEASE,
                assumed: true,
            },
            |lease| Self {
                length: lease.get(),
                assumed: false,
            },
        )
    }

    /// The ring of a lease of this length with `left` of it left.
    #[must_use]
    pub fn ring(self, left: SignedDuration, tone: Tone) -> Graphic {
        Graphic::Lease {
            left: (left.as_secs_f64() / self.length.as_secs_f64()).clamp(0.0, 1.0),
            tone,
            assumed: self.assumed,
        }
    }

    /// In words: `15m`, or `15m, assumed`.
    #[must_use]
    pub fn words(self) -> String {
        let assumed = if self.assumed { ", assumed" } else { "" };
        format!("{}{assumed}", short(self.length))
    }
}

/// A holder whose turn has ended: its newest note since the claim is a `report`, the
/// note `rex-agent` writes each time a worker's turn finishes. It keeps its claim, and
/// renews it, until the orchestrator merges or answers, so its silence isn't news.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Waiting {
    /// When the report was written.
    pub since: Timestamp,
    /// The pull request its notes since the claim name last (`PR #N`), if any: then it
    /// waits for review; without one, for a reply.
    pub pr: Option<u64>,
    /// Whether it has waited [`WAITING_AT_MOST`] or longer: then its strip is quiet.
    pub long: bool,
}

impl Waiting {
    /// What it waits for, in words: `waiting for review · PR #72`, or `reported ·
    /// awaiting a reply`; past [`WAITING_AT_MOST`], `waiting 4h+ · PR #72` or
    /// `reported 4h+ ago · awaiting a reply`.
    pub fn words(self) -> String {
        self.wordings().swap_remove(0)
    }

    /// The longest of its wordings that fits `room` cells, shortest last: the pull
    /// request's number goes last.
    pub fn words_in(self, room: usize) -> String {
        let mut all = self.wordings();
        let last = all.pop().unwrap_or_default();
        all.into_iter()
            .find(|w| crate::canvas::width(w) <= room)
            .unwrap_or(last)
    }

    /// How long a wait past its limit is said to be: `4h+`.
    #[must_use]
    pub fn past_limit() -> String {
        format!("{}h+", WAITING_AT_MOST.as_hours())
    }

    /// Its wordings, longest first.
    fn wordings(self) -> Vec<String> {
        let long = Self::past_limit();
        match (self.pr, self.long) {
            (Some(n), false) => vec![
                format!("waiting for review · PR #{n}"),
                format!("for review · PR #{n}"),
                format!("PR #{n}"),
            ],
            (Some(n), true) => vec![
                format!("waiting {long} · PR #{n}"),
                format!("{long} · PR #{n}"),
                format!("PR #{n}"),
            ],
            (None, false) => vec![
                "reported · awaiting a reply".to_owned(),
                "awaiting a reply".to_owned(),
                "reported".to_owned(),
            ],
            (None, true) => vec![
                format!("reported {long} ago · awaiting a reply"),
                format!("reported {long} ago"),
                format!("{long} ago"),
            ],
        }
    }
}

impl Strip {
    /// What the holder waits for, in the longest wording that fits `room` cells: the gate its
    /// task's run is at, else [`Waiting`]'s; none while it works.
    pub fn waits_in(&self, room: usize) -> Option<String> {
        match (&self.gate, self.waiting) {
            (Some(gate), _) => Some(gate.waiting_in(room)),
            (None, waiting) => waiting.map(|w| w.words_in(room)),
        }
    }

    /// Whether its silence counts: not while its task's run waits at a gate, nor within the
    /// limit of a wait after its report.
    pub fn silence_counts(&self) -> bool {
        self.gate.is_none() && self.waiting.is_none_or(|w| w.long)
    }

    /// How long the holder had written nothing, as far as its notes were read: none when
    /// they never were.
    pub fn silence(&self) -> Option<SignedDuration> {
        let last = self.notes.last().map_or(self.claimed_at, |n| n.created_at);
        self.seen_until
            .map(|until| until.duration_since(last.max(self.claimed_at)))
            .map(|d| d.max(SignedDuration::ZERO))
    }
}

/// Why a strip is tinted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Attention {
    /// The lease ran out.
    Expired,
    /// The lease ends within the warn time.
    LeaseEnding,
    /// No note for [`QUIET_AFTER`], or a wait past [`WAITING_AT_MOST`]: quiet is not
    /// idle, but worth seeing.
    Quiet,
    /// Nothing.
    None,
    /// The holder's turn has ended with a report ([`Waiting`]), or its task's run waits at a
    /// gate: calm, and last.
    Waiting,
}

/// How much a screen says of when a deferral ends, past what [`Model::deferral_end`]
/// always says: the date of one set as a date, and the year of one in another year.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferralForm {
    /// The clock today, else the day: for the graph's note beside an id.
    Day,
    /// The day and the clock: for a list of deferrals, and a task in full.
    Full,
}

/// Something the horizon knows will happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coming {
    /// When.
    pub at: Timestamp,
    /// What, in a few words.
    pub what: String,
    /// More, in a few words.
    pub detail: String,
    /// Whether it needs a look.
    pub kind: ComingKind,
}

/// How a horizon item is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComingKind {
    /// Waits on the human.
    You,
    /// A lease that ends soon.
    Warn,
    /// Plain.
    Plain,
}

/// One project's row on the board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardRow {
    /// The project.
    pub project: ProjectKey,
    /// Its tasks by display status.
    pub counts: BTreeMap<Display, u32>,
}

impl BoardRow {
    /// How many tasks it has.
    pub fn total(&self) -> u32 {
        self.counts.values().sum()
    }

    /// How many are in `display`.
    pub fn count(&self, display: Display) -> u32 {
        self.counts.get(&display).copied().unwrap_or(0)
    }
}

/// Something recorded lately, from the tasks' own times.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    /// When.
    pub at: Timestamp,
    /// The verb.
    pub verb: &'static str,
    /// The rest.
    pub what: String,
}

/// A check, the server's or the UI's own, by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// Its name in words.
    pub name: String,
    /// Which of the server's checks it is, to look it up by; none for the UI's own, and
    /// for one this build doesn't know.
    pub check: Option<DoctorCheck>,
    /// How it came out.
    pub level: CheckLevel,
    /// What it found.
    pub detail: String,
}

/// The vitals from `/metrics`, since `musterd` started.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Vitals {
    /// p95 of `ready` and `show`, ms.
    pub read_p95_ms: Option<f64>,
    /// p95 of `claim` and `close`, ms.
    pub write_p95_ms: Option<f64>,
    /// Each process's working set and limit, bytes.
    pub memory: Vec<(String, f64, Option<f64>)>,
    /// Renewals.
    pub renewals: Option<f64>,
    /// Expiries.
    pub expiries: Option<f64>,
    /// Commit conflicts.
    pub conflicts: Option<f64>,
    /// Store calls past the deadline.
    pub deadline: Option<f64>,
    /// Requests served.
    pub requests: Option<f64>,
    /// When the reaper last passed.
    pub reaper_at: Option<Timestamp>,
    /// When the newest passed export was made.
    pub export_at: Option<Timestamp>,
    /// When the newest restore test passed.
    pub restore_at: Option<Timestamp>,
    /// The notifier's lag p95, s: present once one notice has been measured since
    /// `musterd` started.
    pub notifier_lag_p95_s: Option<f64>,
    /// How many notices' lag was measured since `musterd` started: present when the
    /// server exports the lag at all, zero before the first notice.
    pub notifier_lag_count: Option<f64>,
    /// Notices by kind: present once the notifier exports them.
    pub notices: Vec<(String, f64)>,
    /// Pushes by target: present once push exports them.
    pub pushes: Vec<(String, f64)>,
}

/// The board's counts across projects.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    /// Agents holding a claim.
    pub working: usize,
    /// Ready tasks.
    pub ready: usize,
    /// Claimed tasks.
    pub claimed: usize,
    /// Blocked tasks, on a person or not.
    pub blocked: usize,
    /// Waiting on the human ([`Display::OnYou`]).
    pub on_you: usize,
    /// Those of them that are blocked on a person.
    pub blocked_on_you: usize,
    /// Deferred tasks.
    pub deferred: usize,
    /// Closed today, in the screen's time zone.
    pub closed_today: usize,
}

/// How recently an agent must have made a request to count as live: an idle worker, or
/// an active first responder. The design's orchestrator is silent after 10 minutes
/// (docs/ui/DESIGN.md, P5); `last_seen` moves at most once a minute.
pub const SEEN_WITHIN: SignedDuration = SignedDuration::from_mins(10);

/// What the agents list (`GET /v1/agents`) says of the team.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Crew {
    /// The first responder: of the agents no launcher started (the orchestrator, a
    /// session you run), not a person and not a view, the one seen last; none when
    /// there is none.
    pub first_responder: Option<Responder>,
    /// Workers (agents a launcher started: `rex-agent`, `muster run`) seen within
    /// [`SEEN_WITHIN`] that hold no claim.
    pub idle_workers: usize,
}

/// The first responder, as the agents list shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Responder {
    /// Its id.
    pub agent: AgentId,
    /// Its kind, as recorded (`claude`, or a newer kind's name).
    pub kind: String,
    /// Its latest recorded request.
    pub last_seen: Timestamp,
}

/// What the view knows of an answer an older server may not give: one read as you, or
/// the agents list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Yours<T> {
    /// The server's answer.
    Known(T),
    /// The server is too old to answer.
    TooOld,
    /// The read failed, in words.
    Failed(String),
    /// Not read: a snapshot taken before the UI read it.
    NotRead,
}

/// The moment the graphics are drawn at: their "now", where the words' is [`Model::now`].
///
/// A live view draws once a second, for its clock and its ages, and an image is sent again
/// when it changes. So there the graphics step together, once a minute (docs/ui/DESIGN.md,
/// section 9), rather than each creep by less than a pixel every second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrawnAt {
    /// When the minute began: ages and leases are drawn as of then.
    pub from: Timestamp,
    /// When it ends: a window that runs up to now is drawn to here, so everything in it
    /// is at its own time, and it is never empty.
    pub to: Timestamp,
}

impl DrawnAt {
    /// `now` itself: a still view, which never draws again.
    pub const fn exactly(now: Timestamp) -> Self {
        Self { from: now, to: now }
    }

    /// The clock's minute that `now` is in: a live view.
    pub fn minute_of(now: Timestamp) -> Self {
        const MINUTE: i128 = 60_000_000_000;
        let began = now.as_nanosecond().div_euclid(MINUTE) * MINUTE;
        // Only the last minute there is has no end.
        match (
            Timestamp::from_nanosecond(began),
            Timestamp::from_nanosecond(began + MINUTE),
        ) {
            (Ok(from), Ok(to)) => Self { from, to },
            _ => Self::exactly(now),
        }
    }

    /// The start of a window that slides along with the clock, `since` when it was read at
    /// `read_at`, as the graphics draw it. In a live view it moves on with [`DrawnAt::from`],
    /// not with the poll that reads it next, which would step it a second time.
    pub fn start(self, since: Timestamp, read_at: Timestamp) -> Timestamp {
        if self.from == self.to {
            return since;
        }
        self.from
            .checked_sub(read_at.duration_since(since))
            .map_or(since, |start| Self::minute_of(start).from)
    }
}

/// Everything the screens show, worked out once per snapshot.
#[derive(Debug)]
pub struct Model<'a> {
    /// The answers.
    pub snapshot: &'a Snapshot,
    /// The screens' "now".
    pub now: Timestamp,
    /// The graphics'.
    pub drawn_at: DrawnAt,
    /// The time zone clock times are shown in.
    pub tz: TimeZone,
    /// Whether the UI can vouch.
    pub freshness: Freshness,
    /// How old an answer may be before it can't ([`stale_after`]).
    pub stale_after: SignedDuration,
    /// How much of a lease is left when it is news: what the server warns its holder at, or
    /// [`LEASE_WARN`] from one that doesn't say.
    pub lease_warn: SignedDuration,
    /// The counts.
    pub counts: Counts,
    /// The projects that may have more ready tasks than are counted: the server's list was
    /// cut ([`Snapshot::ready_cut`]), and they have open work that isn't on it.
    pub ready_short: BTreeSet<ProjectKey>,
    /// What waits on the human: the answers a run waits for first, then the most holding.
    pub needs_you: Vec<NeedsYou>,
    /// The questions that wait on each agent, by the task they are on.
    pub asked: BTreeMap<AgentId, Vec<TaskId>>,
    /// The agents' strips, the ones needing a look first.
    pub strips: Vec<Strip>,
    /// What will happen in the next [`HORIZON`].
    pub horizon: Vec<Coming>,
    /// The board.
    pub board: Vec<BoardRow>,
    /// What was recorded in the last [`RECENT`].
    pub recorded: Vec<Recorded>,
    /// What was recorded before that, back to [`EARLIER`], for a tall pane.
    pub earlier: Vec<Recorded>,
    /// Every check: the UI's own two, then the server's.
    pub checks: Vec<Check>,
    /// The vitals.
    pub vitals: Vitals,
    /// The vitals sampled while open.
    pub samples: &'a [VitalSample],
    /// The first responder and the idle workers, from the agents list.
    pub crew: Yours<Crew>,
    /// Every agent in one place, and each project's: the Agents tab (wireframe 12).
    pub team: Team,
    /// A row per machine that reported in the last hour, from the machines list.
    pub machines: Yours<Vec<MachineRow>>,
    /// Whether the strips were marked against read positions ([`Model::mark_unread`]):
    /// a PNG has none, so it can't say what is unread.
    pub reads_known: bool,
}

impl<'a> Model<'a> {
    /// Works out the screens' facts from `snapshot` as of `now`: the snapshot's own
    /// `taken_at` for a PNG, the clock in a pane, so ages keep counting between reads.
    pub fn new(snapshot: &'a Snapshot, now: Timestamp, tz: TimeZone) -> Self {
        Self::stale_past(snapshot, now, tz, STALE_AFTER)
    }

    /// [`Model::new`] of a view that stops vouching for an answer older than `stale_after`
    /// ([`stale_after`] of how often it polls).
    pub fn stale_past(
        snapshot: &'a Snapshot,
        now: Timestamp,
        tz: TimeZone,
        stale_after: SignedDuration,
    ) -> Self {
        Self::drawn(snapshot, now, DrawnAt::exactly(now), tz, stale_after)
    }

    /// [`Model::stale_past`] with the graphics drawn at `drawn_at`.
    pub fn drawn(
        snapshot: &'a Snapshot,
        now: Timestamp,
        drawn_at: DrawnAt,
        tz: TimeZone,
        stale_after: SignedDuration,
    ) -> Self {
        let ready: BTreeSet<&TaskId> = snapshot.ready.iter().collect();
        let display = |t: &TaskView| display(snapshot, t, &ready, now);
        let details: BTreeMap<&TaskId, &TaskDetail> =
            snapshot.details.iter().map(|d| (&d.task.id, d)).collect();
        let open: BTreeSet<&TaskId> = snapshot
            .tasks
            .iter()
            .filter(|t| t.status != Status::Closed)
            .map(|t| &t.id)
            .collect();

        let mut needs_you: Vec<NeedsYou> = snapshot
            .tasks
            .iter()
            .filter_map(|t| {
                let holding = || details.get(&t.id).map(|d| holds(&d.links, &t.id, &open));
                runs::needs_you(t)
                    .then(|| NeedsYou::of(snapshot, t, holding()))
                    .flatten()
            })
            .collect();
        // An answer that a run waits for goes first (docs/procedures.md, "The UI").
        // One whose links weren't read may hold the most: it goes first, not last.
        let held = |n: &NeedsYou| n.holding.as_ref().map_or(usize::MAX, Vec::len);
        needs_you.sort_by(|a, b| {
            let waits = |n: &NeedsYou| n.step.is_some();
            waits(b)
                .cmp(&waits(a))
                .then(held(b).cmp(&held(a)))
                .then(a.since.cmp(&b.since))
        });

        let lease_warn = lease_warn(snapshot);
        let strips = strips(snapshot, &details, now, lease_warn);

        let mut counts = Counts {
            working: strips
                .iter()
                .map(|s| &s.agent)
                .collect::<BTreeSet<_>>()
                .len(),
            ..Counts::default()
        };
        let today = now.to_zoned_datetime(tz.clone()).date();
        for t in &snapshot.tasks {
            match display(t) {
                Display::Ready => counts.ready += 1,
                Display::Claimed => counts.claimed += 1,
                // By its answer awaited, whatever its status: it may be claimed, or open.
                Display::OnYou => {
                    counts.on_you += 1;
                    let status = t.status.known();
                    counts.blocked += usize::from(status == Some(&Status::Blocked));
                    counts.claimed += usize::from(status == Some(&Status::InProgress));
                    counts.blocked_on_you += usize::from(runs::blocked_on_you(t));
                }
                Display::Blocked => counts.blocked += 1,
                Display::Deferred => counts.deferred += 1,
                Display::Closed if t.updated_at.to_zoned_datetime(tz.clone()).date() == today => {
                    counts.closed_today += 1;
                }
                Display::Closed | Display::Waiting => {}
            }
        }

        let horizon = horizon(snapshot, &needs_you, now, lease_warn);
        let board = board(snapshot, display);
        let recent = now.saturating_sub(RECENT).unwrap_or(now);
        let earlier = recorded(
            snapshot,
            now.saturating_sub(EARLIER).unwrap_or(now),
            Some(recent),
        );
        let recorded = recorded(snapshot, recent, None);
        let checks = checks(snapshot);
        let vitals = vitals(snapshot);
        let freshness = freshness(snapshot, now, stale_after);
        let crew = crew(snapshot, now);
        let team = team(snapshot, now);
        let machines = machines(snapshot, now, drawn_at);
        Self {
            snapshot,
            now,
            drawn_at,
            tz,
            freshness,
            stale_after,
            lease_warn,
            counts,
            ready_short: ready_short(snapshot, display),
            needs_you,
            asked: runs::asked_of_agents(&snapshot.tasks),
            strips,
            horizon,
            board,
            recorded,
            earlier,
            checks,
            vitals,
            samples: &snapshot.samples,
            crew,
            team,
            machines,
            reads_known: false,
        }
    }

    /// Marks the strips whose newest note is newer than `read` says the human last
    /// read its agent; an agent `read` doesn't know was never read.
    pub fn mark_unread(&mut self, read: impl Fn(&AgentId) -> Option<Timestamp>) {
        self.reads_known = true;
        for s in &mut self.strips {
            s.unread = s
                .notes
                .last()
                .is_some_and(|n| read(&s.agent).is_none_or(|at| n.created_at > at));
        }
    }

    /// `age` as the graphics draw it: what it was at [`DrawnAt::from`].
    pub fn drawn_age(&self, age: SignedDuration) -> SignedDuration {
        (age - self.now.duration_since(self.drawn_at.from)).max(SignedDuration::ZERO)
    }

    /// The ring of a lease of `length` with `left` of it left, as it was at
    /// [`DrawnAt::from`]; empty as soon as it has run out.
    pub fn ring(&self, length: LeaseLength, left: SignedDuration, tone: Tone) -> Graphic {
        let drawn = if left.is_positive() {
            left + self.now.duration_since(self.drawn_at.from)
        } else {
            left
        };
        length.ring(drawn, tone)
    }

    /// The server's check `check`, when the doctor's report lists it.
    pub fn check(&self, check: DoctorCheck) -> Option<&Check> {
        self.checks.iter().find(|c| c.check == Some(check))
    }

    /// The count of checks at each level.
    pub fn check_levels(&self) -> (usize, usize, usize) {
        let n = |l: CheckLevel| self.checks.iter().filter(|c| c.level == l).count();
        (n(CheckLevel::Ok), n(CheckLevel::Warn), n(CheckLevel::Fail))
    }

    /// `at` as a clock time in the screen's time zone, `HH:MM`.
    pub fn clock(&self, at: Timestamp) -> String {
        at.to_zoned_datetime(self.tz.clone())
            .strftime("%H:%M")
            .to_string()
    }

    /// `at` as a clock time with seconds.
    pub fn clock_s(&self, at: Timestamp) -> String {
        at.to_zoned_datetime(self.tz.clone())
            .strftime("%H:%M:%S")
            .to_string()
    }

    /// When a deferral ends, as every screen says it. One ending at midnight UTC was set
    /// as a date (`muster defer --until 2027-06-30`, which is stored so) and reads as that
    /// date, `2027-06-30`, in every time zone; west of UTC it ends the evening before.
    /// Any other reads in the screen's time zone, with the year when that isn't this one.
    /// The horizon, which looks only [`HORIZON`] ahead, says the clock time instead.
    pub fn deferral_end(&self, at: Timestamp, form: DeferralForm) -> String {
        if at.as_second().rem_euclid(86_400) == 0 && at.subsec_nanosecond() == 0 {
            return at.to_zoned_datetime(TimeZone::UTC).date().to_string();
        }
        let local = at.to_zoned_datetime(self.tz.clone());
        let now = self.now.to_zoned_datetime(self.tz.clone());
        let pattern = match form {
            DeferralForm::Day if local.year() != now.year() => "%Y-%m-%d",
            _ if local.year() != now.year() => "%Y-%m-%d %H:%M",
            DeferralForm::Full => "%b %d %H:%M",
            DeferralForm::Day if local.date() != now.date() => "%b %-d",
            DeferralForm::Day => "%H:%M",
        };
        local.strftime(pattern).to_string()
    }

    /// What a screen says of task `id`'s notes when this poll didn't read them, as they
    /// stayed busy: when the ones shown were read, or that there are none. The `short`
    /// form is for a line that says more.
    pub fn busy_notes(&self, id: &TaskId, short: bool) -> Option<String> {
        let what = self.snapshot.busy_notes.get(id)?.map_or_else(
            || "notes not read".to_owned(),
            |at| format!("notes as of {}", self.clock(at)),
        );
        Some(if short {
            format!("{what}, server busy")
        } else {
            format!("{what} (the server was busy)")
        })
    }

    /// What a detail screen says of task `id`'s notes when they aren't as of now: those of
    /// its `full` read when a later one failed, or without one the poll's
    /// ([`Model::busy_notes`]).
    pub fn old_notes(&self, id: &TaskId, full: bool) -> Option<String> {
        if !full {
            return self.busy_notes(id, false);
        }
        let at = self.kept_until(id)?;
        let clock = self.clock(at);
        Some(format!(
            "notes as of {clock} (the last read of them failed)"
        ))
    }

    /// Up to when task `id`'s full read was current, when a later one failed.
    pub fn kept_until(&self, id: &TaskId) -> Option<Timestamp> {
        self.snapshot.dossiers.as_ref()?.as_of.get(id).copied()
    }

    /// What a card says task `item` holds: the open tasks it blocks, with when its links
    /// were read if that was an earlier poll, or that they weren't read. `none` is said
    /// when they were read and it blocks nothing.
    pub fn holding_words(&self, item: &NeedsYou, none: &str) -> String {
        let busy = self.snapshot.busy_notes.get(&item.id);
        let Some(holding) = &item.holding else {
            return if busy.is_some() {
                "not read (server busy)".to_owned()
            } else {
                "not read".to_owned()
            };
        };
        let words = if holding.is_empty() {
            none.to_owned()
        } else {
            let ids: Vec<String> = holding.iter().map(ToString::to_string).collect();
            ids.join(", ")
        };
        match busy {
            // Said first, so a narrow card never cuts it off.
            Some(Some(at)) => format!("as of {}, server busy: {words}", self.clock(*at)),
            _ => words,
        }
    }

    /// How long ago `at` was, short: `26m`, `1h04m`.
    pub fn ago(&self, at: Timestamp) -> String {
        // A request can be stamped just after the snapshot's time: that is now.
        short(self.now.duration_since(at).max(SignedDuration::ZERO))
    }

    /// Who "you" are, once your push target and inbox were read.
    pub fn you_read(&self) -> Option<&AgentId> {
        self.snapshot.you.as_ref().map(|y| &y.agent)
    }

    /// Your push target as `GET /v1/push` names it (`rex`, `webhook:<name>`), or none
    /// when your notices only wait in your inbox.
    pub fn push(&self) -> Yours<Option<String>> {
        match self.snapshot.you.as_ref().map(|y| &y.push) {
            None => Yours::NotRead,
            Some(Answer::Answered(view)) => Yours::Known(view.target.as_ref().map(|t| match t {
                Growing::Known(t) => t.to_string(),
                Growing::Unknown(name) => name.clone(),
            })),
            Some(Answer::TooOld) => Yours::TooOld,
            Some(Answer::Failed(why)) => Yours::Failed(why.clone()),
        }
    }

    /// Your unread notices: how many `GET /v1/inbox` gave after your read position, and
    /// whether more follow them (a page holds at most 100).
    pub fn unread(&self) -> Yours<(usize, bool)> {
        match self.snapshot.you.as_ref().map(|y| &y.inbox) {
            None => Yours::NotRead,
            Some(Answer::Answered(page)) => Yours::Known((page.notices.len(), page.more)),
            Some(Answer::TooOld) => Yours::TooOld,
            Some(Answer::Failed(why)) => Yours::Failed(why.clone()),
        }
    }

    /// How many tasks are ready, `500+` where there may be more ([`Model::ready_short`]).
    pub fn ready(&self) -> String {
        let more = if self.ready_short.is_empty() { "" } else { "+" };
        format!("{}{more}", self.counts.ready)
    }

    /// `n`, the ready tasks counted in `project`, as [`Model::ready`] says it; none where
    /// there are none.
    pub fn ready_in(&self, project: &ProjectKey, n: impl std::fmt::Display) -> Option<String> {
        let n = n.to_string();
        if self.ready_short.contains(project) {
            return Some(format!("{n}+"));
        }
        (n != "0").then_some(n)
    }

    /// ` (the first 500)`, the number being [`Model::ready`]'s, after a count of the ready that
    /// may be short, where there is room.
    pub fn ready_listed(&self) -> String {
        if self.ready_short.is_empty() {
            String::new()
        } else {
            format!(" {}", self.first_listed())
        }
    }

    /// What of the ready tasks the server lists: those counted as ready. It lists a task whose
    /// claim has expired too, which is shown as claimed.
    pub(crate) fn first_listed(&self) -> String {
        format!("(the first {})", self.counts.ready)
    }

    /// The tasks counted as ready, in the server's order.
    pub fn ready_tasks(&self) -> Vec<&'a TaskView> {
        let ready: BTreeSet<&TaskId> = self.snapshot.ready.iter().collect();
        let counted: BTreeMap<&TaskId, &TaskView> = self
            .snapshot
            .tasks
            .iter()
            .filter(|t| display(self.snapshot, t, &ready, self.now) == Display::Ready)
            .map(|t| (&t.id, t))
            .collect();
        let listed = self.snapshot.ready.iter();
        listed.filter_map(|id| counted.get(id).copied()).collect()
    }

    /// The task's display status.
    pub fn display_of(&self, task: &TaskView) -> Display {
        let ready: BTreeSet<&TaskId> = self.snapshot.ready.iter().collect();
        display(self.snapshot, task, &ready, self.now)
    }
}

/// One machine under the vitals (GitHub #227): its load over the last hour, and how it
/// stands by `muster-core`'s rule, which `muster doctor`'s `machine_pressure` applies too.
#[derive(Debug, Clone, PartialEq)]
pub struct MachineRow {
    /// The machine.
    pub machine: Machine,
    /// How it stands now.
    pub state: MachineState,
    /// Its load per CPU in each sample of the last hour, oldest first: 1 is every CPU
    /// busy.
    pub load: Vec<f64>,
    /// When each of [`MachineRow::load`] was taken, across that hour: 0 is an hour ago, 1
    /// is now.
    pub at: Vec<f64>,
    /// Its newest sample.
    pub last: MachineSampleView,
}

impl MachineRow {
    /// The load per CPU from which the CPU is strained, where the kernel reports no CPU
    /// pressure ([`Strain::LOAD_PER_CPU`]).
    pub const LOAD_LIMIT: f64 = Strain::LOAD_PER_CPU;

    /// The chart's time axis. One missed report is bridged, a longer silence is a gap,
    /// and a report stands for a minute and a half.
    pub fn axis(&self) -> Axis {
        Axis::Time {
            at: self.at.clone(),
            gap: share_of_window(MachineSample::EVERY * 5 / 2),
            hold: share_of_window(MachineSample::EVERY * 3 / 2),
        }
    }

    /// Its newest load per CPU.
    pub fn load_now(&self) -> f64 {
        load_per_cpu(&self.last)
    }

    /// Its newest share of memory in use, 0 to 1.
    pub fn memory_used(&self) -> f64 {
        share_used(self.last.memory_available_mib, self.last.memory_total_mib)
    }

    /// Its newest share of the watched disk in use, 0 to 1.
    pub fn disk_used(&self) -> f64 {
        share_used(self.last.disk_free_mib, self.last.disk_total_mib)
    }
}

/// The share of `total` that `free` leaves in use, to a thousandth; nothing of nothing.
fn share_used(free: u64, total: u64) -> f64 {
    if total == 0 {
        return 0.0;
    }
    let permille = u128::from(total - free.min(total)) * 1000 / u128::from(total);
    // At most 1000, which a u16 holds.
    u16::try_from(permille).map_or(1.0, |p| f64::from(p) / 1000.0)
}

/// The load per CPU of a sample.
fn load_per_cpu(s: &MachineSampleView) -> f64 {
    s.load / f64::from(s.cpus.max(1))
}

/// `d` as a share of the hour the machines' charts span ([`MACHINES_SINCE`]).
fn share_of_window(d: SignedDuration) -> f64 {
    d.as_secs_f64() / MACHINES_SINCE.as_secs_f64()
}

/// A row per machine in the machines list, in machine order, as of `now`, its chart's as of
/// `drawn_at`.
fn machines(snapshot: &Snapshot, now: Timestamp, drawn_at: DrawnAt) -> Yours<Vec<MachineRow>> {
    let list = match &snapshot.machines {
        None => return Yours::NotRead,
        Some(Answer::TooOld) => return Yours::TooOld,
        Some(Answer::Failed(why)) => return Yours::Failed(why.clone()),
        Some(Answer::Answered(list)) => list,
    };
    Yours::Known(
        list.machines
            .iter()
            .filter_map(|m| {
                let newest = m.samples.last()?.clone();
                let samples: Vec<_> = m.samples.iter().map(|s| s.sample(&m.machine)).collect();
                // Only what the chart's hour holds: an old snapshot's samples may be
                // past it.
                let (at, load) = m
                    .samples
                    .iter()
                    .filter_map(|s| {
                        let ago = share_of_window(drawn_at.from.duration_since(s.at));
                        (ago <= 1.0).then(|| (1.0 - ago.max(0.0), load_per_cpu(s)))
                    })
                    .unzip();
                Some(MachineRow {
                    machine: m.machine.clone(),
                    state: assess_machine(&samples, now),
                    load,
                    at,
                    last: newest,
                })
            })
            .collect(),
    )
}

/// The first responder and the idle workers, from the agents list as of `now`. A person
/// (`<machine>:human`, or an agent of kind `human`), a view (`<machine>:muster-ui`, which
/// reads as itself) and a machine's reporter (`<machine>:muster-host`) are none of them;
/// nor is a retired agent.
fn crew(snapshot: &Snapshot, now: Timestamp) -> Yours<Crew> {
    let list = match &snapshot.agents {
        None => return Yours::NotRead,
        Some(Answer::TooOld) => return Yours::TooOld,
        Some(Answer::Failed(why)) => return Yours::Failed(why.clone()),
        Some(Answer::Answered(list)) => list,
    };
    let team = |a: &&AgentView| {
        a.retired_at.is_none()
            && a.kind != AgentKind::Human
            && a.name != Agent::HUMAN
            && a.name != crate::VIEWER
            && a.name != muster::commands::host::REPORTER
    };
    let idle_workers = list
        .agents
        .iter()
        .filter(team)
        .filter(|a| {
            a.launcher.is_some()
                && a.claims.is_empty()
                && now.duration_since(a.last_seen) <= SEEN_WITHIN
        })
        .count();
    let first_responder = list
        .agents
        .iter()
        .filter(team)
        .filter(|a| a.launcher.is_none())
        .max_by_key(|a| a.last_seen)
        .map(|a| Responder {
            agent: a.agent.clone(),
            kind: match &a.kind {
                Growing::Known(kind) => kind.to_string(),
                Growing::Unknown(name) => name.clone(),
            },
            last_seen: a.last_seen,
        });
    Yours::Known(Crew {
        first_responder,
        idle_workers,
    })
}

/// How long after a worker with no claim was last seen it is still listed as finished
/// (docs/ui/DESIGN.md, section 12).
pub const FINISHED_WITHIN: SignedDuration = SignedDuration::from_hours(24 * 7);

/// An agent as the Agents tab lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    /// Its id.
    pub agent: AgentId,
    /// Its kind, as recorded; empty for a claim's holder the agents list doesn't have.
    pub kind: String,
    /// Its model, as it reported it.
    pub model: Option<String>,
    /// What started it, if a launcher did.
    pub launcher: Option<String>,
    /// Its first request, when the agents list has it.
    pub first_seen: Option<Timestamp>,
    /// Its latest recorded request, when the agents list has it.
    pub last_seen: Option<Timestamp>,
    /// The tasks it holds a claim on, in id order.
    pub claims: Vec<TaskId>,
}

impl Member {
    /// Whether it was seen within [`SEEN_WITHIN`] of `now`.
    pub fn live(&self, now: Timestamp) -> bool {
        self.last_seen
            .is_some_and(|at| now.duration_since(at) <= SEEN_WITHIN)
    }
}

/// An agent no launcher started that watches a project's task notices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Orchestrator {
    /// The agent.
    pub member: Member,
    /// The projects its subscriptions name.
    pub named: BTreeSet<ProjectKey>,
    /// Whether one of them is for every project.
    pub every: bool,
    /// Seen within [`SEEN_WITHIN`], or first responder of a project with active work:
    /// the others are other sessions, folded.
    pub current: bool,
    /// The projects it is first responder for, but the paused ones.
    pub first: Vec<ProjectKey>,
    /// The projects it watches where another answers first, but the paused ones.
    pub second: Vec<ProjectKey>,
}

/// A claim, under its task's project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Work {
    /// The holder.
    pub member: Member,
    /// The task.
    pub task: TaskId,
}

/// A worker that holds nothing, under the project of the task it was placed by: the one
/// with the latest `updated_at` whose `last_claim` names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Past {
    /// The worker.
    pub member: Member,
    /// That task.
    pub task: TaskId,
    /// How that claim or its task ended, in words: `closed done`, `released`.
    pub how: String,
    /// The task's `updated_at`: the record has no time for the claim's end.
    pub at: Timestamp,
}

/// One project's part of the team.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectTeam {
    /// Its key.
    pub key: ProjectKey,
    /// Its first responder; none when nobody watches it, or the server doesn't say.
    pub first: Option<AgentId>,
    /// The other current orchestrators that watch it.
    pub watching: usize,
    /// Workers' claims, by task.
    pub holding: Vec<Work>,
    /// A person's or an orchestrator's claims: holding, but not active work.
    pub by_hand: Vec<Work>,
    /// Workers with no claim seen within [`SEEN_WITHIN`], the latest first.
    pub idle: Vec<Past>,
    /// Workers with no claim last seen within [`FINISHED_WITHIN`], the latest first.
    pub finished: Vec<Past>,
    /// Ready tasks.
    pub ready: usize,
    /// Tasks waiting on the human.
    pub on_you: Vec<TaskId>,
    /// Whether it has a task that isn't closed.
    pub open: bool,
    /// Whether it has no active work and no live first responder.
    pub paused: bool,
}

impl ProjectTeam {
    /// Whether a worker holds a claim there, so someone should be watching it.
    pub fn active(&self) -> bool {
        !self.holding.is_empty()
    }

    /// The agents that hold a claim there, each counted once.
    pub fn holders(&self) -> usize {
        self.holding
            .iter()
            .chain(&self.by_hand)
            .map(|w| &w.member.agent)
            .collect::<BTreeSet<_>>()
            .len()
    }

    /// Whether there is anything of it to list: a task that isn't closed, or a worker.
    pub fn listed(&self) -> bool {
        self.open
            || self.active()
            || !self.by_hand.is_empty()
            || !self.idle.is_empty()
            || !self.finished.is_empty()
    }
}

/// Every agent in one place (docs/ui/DESIGN.md, section 12), by the first of these that
/// fits it: a person or a view, an orchestrator, a worker, not tied to a project.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Team {
    /// The agents list was read. Without it only the claims' holders are placed, and
    /// nothing is known of the orchestrators, the idle or who answers for a project.
    pub listed: bool,
    /// The server doesn't say what an agent watches, so the orchestrators are every
    /// agent today's rule matches, their projects not known.
    pub inferred: bool,
    /// The orchestrators: the current ones first, by their first project, then the
    /// other sessions, the latest seen first.
    pub orchestrators: Vec<Orchestrator>,
    /// People, then views, then reporters, each by id.
    pub people: Vec<Member>,
    /// Agents with no project to be listed under.
    pub untied: Vec<Member>,
    /// Each project, in key order.
    pub projects: Vec<ProjectTeam>,
}

impl Team {
    /// The current orchestrators.
    pub fn current(&self) -> impl Iterator<Item = &Orchestrator> {
        self.orchestrators.iter().filter(|o| o.current)
    }

    /// The other sessions.
    pub fn others(&self) -> impl Iterator<Item = &Orchestrator> {
        self.orchestrators.iter().filter(|o| !o.current)
    }

    /// The orchestrator `agent` is.
    pub fn orchestrator(&self, agent: &AgentId) -> Option<&Orchestrator> {
        self.orchestrators.iter().find(|o| o.member.agent == *agent)
    }

    /// Whether each project's first responder, and so what is paused, is known: the
    /// list was read, and it says what each agent watches.
    pub const fn responders_known(&self) -> bool {
        self.listed && !self.inferred
    }

    /// The current orchestrator, when there is exactly one: the overview then names it
    /// wherever it names a first responder, as the attention line does.
    pub fn only(&self) -> Option<&Orchestrator> {
        let mut current = self.current();
        let one = current.next()?;
        (self.responders_known() && current.next().is_none()).then_some(one)
    }

    /// The current orchestrators, when there are two or more: the overview then draws
    /// a line for each (docs/ui/DESIGN.md, section 12). With one, with none, or where
    /// what each watches isn't known, it draws as it does for one.
    pub fn several(&self) -> Option<Vec<&Orchestrator>> {
        let current: Vec<&Orchestrator> = self.current().collect();
        (self.responders_known() && current.len() > 1).then_some(current)
    }

    /// The projects with active work that no live orchestrator answers for, each with
    /// its first responder, quiet as of `now`, or none when nobody watches it. None
    /// where the first responders aren't known. A paused project has no active work,
    /// and a person's or an orchestrator's claim isn't any, so neither is here.
    pub fn uncovered(
        &self,
        now: Timestamp,
    ) -> impl Iterator<Item = (&ProjectTeam, Option<&Orchestrator>)> {
        let known = self.responders_known();
        self.projects
            .iter()
            .filter(move |p| known && p.active())
            .filter_map(move |p| {
                let first = p.first.as_ref().and_then(|a| self.orchestrator(a));
                (!first.is_some_and(|o| o.member.live(now))).then_some((p, first))
            })
    }
}

/// Whether an agent is a person, a view or a reporter: listed, never a responder.
fn person_or_view(kind: &str, name: &str) -> bool {
    kind == "human"
        || name == Agent::HUMAN
        || name == crate::VIEWER
        || name == muster::commands::host::REPORTER
}

/// The agents of the list and every claim's holder, with the claims the tasks record.
fn members(snapshot: &Snapshot) -> BTreeMap<AgentId, (Member, Option<&AgentView>)> {
    let list = match &snapshot.agents {
        Some(Answer::Answered(list)) => list.agents.as_slice(),
        _ => &[],
    };
    let mut members: BTreeMap<AgentId, (Member, Option<&AgentView>)> = list
        .iter()
        .filter(|a| a.retired_at.is_none())
        .map(|a| {
            let member = Member {
                agent: a.agent.clone(),
                kind: match &a.kind {
                    Growing::Known(kind) => kind.to_string(),
                    Growing::Unknown(name) => name.clone(),
                },
                model: a.model.clone(),
                launcher: a.launcher.clone(),
                first_seen: Some(a.first_seen),
                last_seen: Some(a.last_seen),
                claims: Vec::new(),
            };
            (a.agent.clone(), (member, Some(a)))
        })
        .collect();
    for task in &snapshot.tasks {
        let Some(claim) = &task.claim else { continue };
        let unlisted = || {
            let member = Member {
                agent: claim.agent.clone(),
                kind: String::new(),
                model: None,
                launcher: None,
                first_seen: None,
                last_seen: None,
                claims: Vec::new(),
            };
            (member, None)
        };
        let (member, _) = members.entry(claim.agent.clone()).or_insert_with(unlisted);
        member.claims.push(task.id.clone());
    }
    for (member, _) in members.values_mut() {
        member.claims.sort();
    }
    members
}

/// The task that places each agent with no claim: the latest `updated_at` whose
/// `last_claim` names it, ties to the higher id.
fn placing(snapshot: &Snapshot) -> BTreeMap<&AgentId, &TaskView> {
    let mut placed: BTreeMap<&AgentId, &TaskView> = BTreeMap::new();
    for task in &snapshot.tasks {
        let Some(last) = &task.last_claim else {
            continue;
        };
        let held = placed.entry(&last.agent).or_insert(task);
        if (task.updated_at, &task.id) > (held.updated_at, &held.id) {
            *held = task;
        }
    }
    placed
}

/// How the claim that places a worker ended, in words.
fn ended(task: &TaskView) -> String {
    match task.status {
        Growing::Known(Status::Closed) => {
            let outcome = task.outcome.as_ref().map(word).unwrap_or_default();
            format!("closed {outcome}").trim_end().to_owned()
        }
        Growing::Known(Status::Blocked) => "blocked".to_owned(),
        _ => task
            .last_claim
            .as_ref()
            .map_or_else(String::new, |c| word(&c.ended)),
    }
}

/// A value of the API as it spells it.
fn word(value: &impl serde::Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// The first responder of `project`: of the orchestrators that watch it, one seen lately
/// before one that wasn't; among those, one that names it before one that watches every
/// project, then the longest running, then by id; among the rest, the latest seen, then
/// by id. So it doesn't flip with each minute's `last_seen`.
fn first_responder(
    orchestrators: &[Orchestrator],
    project: &ProjectKey,
    now: Timestamp,
) -> Option<AgentId> {
    let watches = |o: &&Orchestrator| o.every || o.named.contains(project);
    let live = orchestrators
        .iter()
        .filter(watches)
        .filter(|o| o.member.live(now))
        .min_by_key(|o| {
            (
                !o.named.contains(project),
                o.member.first_seen,
                &o.member.agent,
            )
        });
    live.or_else(|| {
        orchestrators
            .iter()
            .filter(watches)
            .min_by_key(|o| (std::cmp::Reverse(o.member.last_seen), &o.member.agent))
    })
    .map(|o| o.member.agent.clone())
}

/// Each project with its counts from the tasks, and no agent yet.
fn project_teams(snapshot: &Snapshot, now: Timestamp) -> BTreeMap<ProjectKey, ProjectTeam> {
    let new = |key: &ProjectKey| ProjectTeam {
        key: key.clone(),
        first: None,
        watching: 0,
        holding: Vec::new(),
        by_hand: Vec::new(),
        idle: Vec::new(),
        finished: Vec::new(),
        ready: 0,
        on_you: Vec::new(),
        open: false,
        paused: false,
    };
    let mut projects: BTreeMap<ProjectKey, ProjectTeam> = snapshot
        .projects
        .iter()
        .map(|p| (p.key.clone(), new(&p.key)))
        .collect();
    let ready: BTreeSet<&TaskId> = snapshot.ready.iter().collect();
    for task in &snapshot.tasks {
        let project = projects
            .entry(task.id.project.clone())
            .or_insert_with(|| new(&task.id.project));
        match display(snapshot, task, &ready, now) {
            Display::Closed => continue,
            Display::Ready => project.ready += 1,
            Display::OnYou => project.on_you.push(task.id.clone()),
            _ => {}
        }
        project.open = true;
    }
    projects
}

/// Places every agent (`snapshot`'s list, and any claim's holder it doesn't have) as of
/// `now`.
fn team(snapshot: &Snapshot, now: Timestamp) -> Team {
    let members = members(snapshot);
    let inferred = matches!(&snapshot.agents, Some(Answer::Answered(list))
        if !list.agents.is_empty() && list.agents.iter().all(|a| a.watching.is_none()));
    let placed = placing(snapshot);
    let mut team = Team {
        listed: matches!(snapshot.agents, Some(Answer::Answered(_))),
        inferred,
        ..Team::default()
    };
    let mut projects = project_teams(snapshot, now);
    let mut workers = Vec::new();
    for (member, view) in members.into_values() {
        let name = member.agent.name();
        let listed = view.is_some();
        let named = view.and_then(|v| v.watching.clone()).unwrap_or_default();
        let every = view.and_then(|v| v.watching_every_project) == Some(true);
        let orchestrates =
            listed && member.launcher.is_none() && (inferred || every || !named.is_empty());
        if person_or_view(&member.kind, name) {
            by_hand(&mut projects, &member);
            team.people.push(member);
        } else if orchestrates {
            by_hand(&mut projects, &member);
            team.orchestrators.push(Orchestrator {
                member,
                named,
                every,
                current: true,
                first: Vec::new(),
                second: Vec::new(),
            });
        } else {
            workers.push(member);
        }
    }
    for member in workers {
        place(&mut team, &mut projects, member, &placed, now);
    }
    answer_for(&mut team, &mut projects, now);
    for p in projects.values_mut() {
        p.holding
            .sort_by(|a, b| (&a.task, &a.member.agent).cmp(&(&b.task, &b.member.agent)));
        let latest = |p: &Past| {
            (
                std::cmp::Reverse(p.member.last_seen),
                p.member.agent.clone(),
            )
        };
        p.idle.sort_by_key(latest);
        p.finished.sort_by_key(latest);
    }
    team.projects = projects.into_values().collect();
    // People, then views, then reporters.
    let rank = |a: &Member| match a.agent.name() {
        n if n == crate::VIEWER => 1,
        n if n == muster::commands::host::REPORTER => 2,
        _ => 0,
    };
    team.people
        .sort_by(|a, b| (rank(a), &a.agent).cmp(&(rank(b), &b.agent)));
    team
}

/// Counts a person's or an orchestrator's claims under their projects.
fn by_hand(projects: &mut BTreeMap<ProjectKey, ProjectTeam>, member: &Member) {
    for task in &member.claims {
        if let Some(p) = projects.get_mut(&task.project) {
            p.by_hand.push(Work {
                member: member.clone(),
                task: task.clone(),
            });
        }
    }
}

/// Places an agent that is neither a person nor an orchestrator: a worker under its
/// claims' projects, or under the project of its placing task, idle or finished; else
/// not tied to a project.
fn place(
    team: &mut Team,
    projects: &mut BTreeMap<ProjectKey, ProjectTeam>,
    member: Member,
    placed: &BTreeMap<&AgentId, &TaskView>,
    now: Timestamp,
) {
    if !member.claims.is_empty() {
        for task in &member.claims {
            if let Some(p) = projects.get_mut(&task.project) {
                p.holding.push(Work {
                    member: member.clone(),
                    task: task.clone(),
                });
            }
        }
        return;
    }
    let task = placed.get(&member.agent);
    let worker = member.launcher.is_some() || task.is_some();
    let gone = member
        .last_seen
        .is_none_or(|at| now.duration_since(at) >= FINISHED_WITHIN);
    if worker && gone {
        return;
    }
    let Some((task, project)) = task.and_then(|t| Some((t, projects.get_mut(&t.id.project)?)))
    else {
        team.untied.push(member);
        return;
    };
    let live = member.live(now);
    let past = Past {
        member,
        task: task.id.clone(),
        how: ended(task),
        at: task.updated_at,
    };
    if live {
        project.idle.push(past);
    } else {
        project.finished.push(past);
    }
}

/// Gives each project its first responder and each orchestrator its projects, says
/// which are current and which projects are paused, and orders the orchestrators.
fn answer_for(team: &mut Team, projects: &mut BTreeMap<ProjectKey, ProjectTeam>, now: Timestamp) {
    // Without what each watches, nothing is known of who answers for a project.
    if !team.responders_known() {
        team.orchestrators.sort_by_key(|o| {
            (
                std::cmp::Reverse(o.member.last_seen),
                o.member.agent.clone(),
            )
        });
        return;
    }
    let mut active = BTreeSet::new();
    for p in projects.values_mut() {
        p.first = first_responder(&team.orchestrators, &p.key, now);
        let live = p.first.as_ref().is_some_and(|a| {
            team.orchestrators
                .iter()
                .any(|o| o.member.agent == *a && o.member.live(now))
        });
        p.paused = !p.active() && !live;
        if p.active() {
            active.extend(p.first.clone());
        }
    }
    for o in &mut team.orchestrators {
        o.current = o.member.live(now) || active.contains(&o.member.agent);
    }
    for p in projects.values_mut().filter(|p| !p.paused) {
        for o in &mut team.orchestrators {
            if p.first.as_ref() == Some(&o.member.agent) {
                o.first.push(p.key.clone());
            } else if o.named.contains(&p.key) || (o.every && p.listed()) {
                o.second.push(p.key.clone());
                p.watching += usize::from(o.current);
            }
        }
    }
    team.orchestrators.sort_by_key(|o| {
        let seen = std::cmp::Reverse(o.member.last_seen);
        (
            !o.current,
            o.current
                .then(|| (o.first.is_empty(), o.first.first().cloned())),
            o.current.then_some(o.member.first_seen),
            seen,
            o.member.agent.clone(),
        )
    });
}

/// One strip per claim, the ones needing a look first.
fn strips(
    snapshot: &Snapshot,
    details: &BTreeMap<&TaskId, &TaskDetail>,
    now: Timestamp,
    lease_warn: SignedDuration,
) -> Vec<Strip> {
    let mut strips: Vec<Strip> = snapshot
        .tasks
        .iter()
        .filter_map(|t| {
            let claim = t.claim.as_ref()?;
            let notes = details
                .get(&t.id)
                .and_then(|d| d.notes.clone())
                .unwrap_or_default()
                .into_iter()
                // A stranger's comment says nothing of the holder: not that it is at work, nor
                // that its report has been answered.
                .filter(|n| n.created_at >= claim.claimed_at && !crate::focus::is_outside(n))
                .collect::<Vec<_>>();
            let seen_until = match snapshot.busy_notes.get(&t.id) {
                Some(read_at) => *read_at,
                None => details.contains_key(&t.id).then_some(now),
            };
            let last = notes
                .last()
                .map_or(claim.claimed_at, |n| n.created_at.max(claim.claimed_at));
            let waiting = seen_until.and_then(|until| waiting(&notes, until));
            let gate = runs::gate(snapshot, t);
            let quiet = seen_until.is_some_and(|until| until.duration_since(last) >= QUIET_AFTER);
            let attention = if claim.lease_until <= now {
                Attention::Expired
            } else if claim.lease_until.duration_since(now) < lease_warn {
                Attention::LeaseEnding
            } else if gate.is_some() || waiting.is_some_and(|w| !w.long) {
                Attention::Waiting
            } else if waiting.is_some() || quiet {
                Attention::Quiet
            } else {
                Attention::None
            };
            Some(Strip {
                agent: claim.agent.clone(),
                task: t.id.clone(),
                title: t.title.as_str().to_owned(),
                claimed_at: claim.claimed_at,
                lease_until: claim.lease_until,
                lease: LeaseLength::of(claim),
                notes,
                seen_until,
                attention,
                waiting,
                gate,
                unread: false,
            })
        })
        .collect();
    strips.sort_by(|a, b| {
        a.attention
            .cmp(&b.attention)
            .then(a.lease_until.cmp(&b.lease_until))
    });
    strips
}

/// The holder's wait, when its newest note (of `notes`, oldest first) is a report.
fn waiting(notes: &[NoteView], now: Timestamp) -> Option<Waiting> {
    let newest = notes.last()?;
    if newest.kind != Growing::Known(NoteKind::Report) {
        return None;
    }
    Some(Waiting {
        since: newest.created_at,
        pr: notes.iter().rev().find_map(|n| pr_named(&n.body)),
        long: now.duration_since(newest.created_at) >= WAITING_AT_MOST,
    })
}

/// The last pull request `text` names as `PR #N`, `pull request #N` or a link's
/// `pull/N`, any case: a number needs the `#` or the `pull/` before it, so `PR 2
/// days` names none, and neither does an issue's bare `#N`.
pub fn pr_named(text: &str) -> Option<u64> {
    prs_named(text).last().copied()
}

/// Every pull request `text` names, by [`pr_named`]'s rule, in the order they appear.
pub fn prs_named(text: &str) -> Vec<u64> {
    let lower = text.to_lowercase();
    let mut found: Vec<(usize, u64)> = Vec::new();
    for (lead, hash) in [("pr", true), ("pull request", true), ("pull/", false)] {
        for (at, _) in lower.match_indices(lead) {
            let before = lower[..at].chars().next_back();
            if before.is_some_and(char::is_alphanumeric) {
                continue;
            }
            let mut rest = &lower[at + lead.len()..];
            if hash {
                rest = rest.strip_prefix(' ').unwrap_or(rest);
                let Some(after) = rest.strip_prefix('#') else {
                    continue;
                };
                rest = after;
            }
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if digits.is_empty() || rest[digits.len()..].starts_with(char::is_alphanumeric) {
                continue;
            }
            if let Ok(n) = digits.parse() {
                found.push((at, n));
            }
        }
    }
    found.sort_by_key(|(at, _)| *at);
    found.into_iter().map(|(_, n)| n).collect()
}

/// [`Model::ready_short`], each task's status being what `display` says.
fn ready_short(
    snapshot: &Snapshot,
    display: impl Fn(&TaskView) -> Display,
) -> BTreeSet<ProjectKey> {
    if !snapshot.ready_cut() {
        return BTreeSet::new();
    }
    let open =
        |t: &&TaskView| t.status.known() == Some(&Status::Open) && display(t) == Display::Waiting;
    snapshot
        .tasks
        .iter()
        .filter(open)
        .filter(|t| t.kind.known() != Some(&TaskKind::Epic))
        .filter(|t| runs::gate(snapshot, t).is_none())
        .map(|t| t.id.project.clone())
        .collect()
}

/// The state of a task shown as waiting that nothing read says it waits for, when the list of
/// the ready was cut.
pub(crate) const PAST_THE_LIST: &str = "may be ready, past those the server lists";

/// The display status of a task of `snapshot`.
pub fn display(
    snapshot: &Snapshot,
    task: &TaskView,
    ready: &BTreeSet<&TaskId>,
    now: Timestamp,
) -> Display {
    if runs::held_by_you(snapshot, task) {
        return Display::OnYou;
    }
    display_alone(task, ready, now)
}

/// A task's display status by its own record, whatever its run waits for.
pub(crate) fn display_alone(task: &TaskView, ready: &BTreeSet<&TaskId>, now: Timestamp) -> Display {
    match task.status.known() {
        Some(Status::Closed) => Display::Closed,
        _ if runs::blocked_on_you(task) => Display::OnYou,
        Some(Status::InProgress) => Display::Claimed,
        Some(Status::Blocked) => Display::Blocked,
        Some(Status::Open) if task.defer_until.is_some_and(|d| d > now) => Display::Deferred,
        Some(Status::Open) if ready.contains(&task.id) => Display::Ready,
        // An open task the server doesn't call ready waits on something; a status this
        // build doesn't know is shown as waiting too, never as ready.
        _ => Display::Waiting,
    }
}

/// The open tasks `id` blocks.
fn holds(links: &[LinkView], id: &TaskId, open: &BTreeSet<&TaskId>) -> Vec<TaskId> {
    links
        .iter()
        .filter(|l| l.kind == LinkKind::Blocks && &l.from == id && open.contains(&l.to))
        .map(|l| l.to.clone())
        .collect()
}

fn freshness(snapshot: &Snapshot, now: Timestamp, stale_after: SignedDuration) -> Freshness {
    match (&snapshot.failure, snapshot.answered_at) {
        (Some(why), last_good) => Freshness::CannotVouch {
            last_good,
            why: why.clone(),
        },
        (None, None) => Freshness::CannotVouch {
            last_good: None,
            why: "no answer yet".to_owned(),
        },
        (None, Some(at)) => {
            let age = now.duration_since(at);
            if age > stale_after {
                Freshness::CannotVouch {
                    last_good: Some(at),
                    why: format!("no answer for {}", short(age)),
                }
            } else {
                Freshness::Live { age }
            }
        }
    }
}

/// How much of a lease is left when the server warns its holder, or its default where it
/// doesn't say.
fn lease_warn(snapshot: &Snapshot) -> SignedDuration {
    let said = snapshot.status.as_ref();
    said.and_then(|s| s.lease_warn_before.as_ref()?.parse().ok())
        .unwrap_or(LEASE_WARN)
}

fn horizon(
    snapshot: &Snapshot,
    needs_you: &[NeedsYou],
    now: Timestamp,
    lease_warn: SignedDuration,
) -> Vec<Coming> {
    let until = now.saturating_add(HORIZON).unwrap_or(now);
    let mut out = Vec::new();
    if !needs_you.is_empty() {
        out.push(Coming {
            at: now,
            what: need_you(needs_you.len()),
            detail: "answer, or they wait".to_owned(),
            kind: ComingKind::You,
        });
    }
    for t in &snapshot.tasks {
        // A lease is renewed every few minutes, so only one about to lapse is news.
        if let Some(c) = &t.claim
            && c.lease_until > now
            && c.lease_until.duration_since(now) < lease_warn
        {
            out.push(Coming {
                at: c.lease_until,
                what: format!("{} lease ends", t.id),
                detail: format!("{} · unless renewed", c.agent),
                kind: ComingKind::Warn,
            });
        }
        out.extend(sitting(snapshot, t, now));
        if t.status == Status::Open
            && let Some(d) = t.defer_until
            && d > now
            && d <= until
        {
            out.push(Coming {
                at: d,
                what: format!("{} deferral ends", t.id),
                detail: t.title.as_str().to_owned(),
                kind: ComingKind::Plain,
            });
        }
    }
    out.sort_by_key(|c| c.at);
    out
}

/// `task`'s run, when it has sat at one step for [`STEP_AT_MOST`]. Its work sits only when the run
/// was sent back to it and nobody holds it: a holder's strip says how that goes, and a task not
/// begun is the backlog's. Nor does one that waits on you: the queue has it, with its age.
fn sitting(snapshot: &Snapshot, task: &TaskView, now: Timestamp) -> Option<Coming> {
    let at = runs::at(task)?;
    let gated = runs::gate(snapshot, task).is_some();
    let long = now.duration_since(at.since);
    if long < STEP_AT_MOST
        || (!gated && (task.claim.is_some() || at.round == 1))
        || runs::held_by_you(snapshot, task)
        || task.defer_until.is_some_and(|until| until > now)
    {
        return None;
    }
    Some(Coming {
        at: now,
        what: format!("{} at {} for {}", task.id, at.badge(), short(long)),
        detail: task.title.as_str().to_owned(),
        kind: ComingKind::Warn,
    })
}

fn board(snapshot: &Snapshot, display: impl Fn(&TaskView) -> Display) -> Vec<BoardRow> {
    let mut rows: BTreeMap<ProjectKey, BTreeMap<Display, u32>> = snapshot
        .projects
        .iter()
        .map(|p| (p.key.clone(), BTreeMap::new()))
        .collect();
    for t in &snapshot.tasks {
        *rows
            .entry(t.id.project.clone())
            .or_default()
            .entry(display(t))
            .or_default() += 1;
    }
    rows.into_iter()
        .filter(|(_, c)| !c.is_empty())
        .map(|(project, counts)| BoardRow { project, counts })
        .collect()
}

/// What was recorded from `since`, and before `until` when given, newest first.
fn recorded(snapshot: &Snapshot, since: Timestamp, until: Option<Timestamp>) -> Vec<Recorded> {
    let mut out = Vec::new();
    for t in &snapshot.tasks {
        if t.status == Status::Closed && t.updated_at >= since {
            let how = match t.outcome.as_ref().and_then(|o| o.known()) {
                Some(Outcome::Done) | None => String::new(),
                Some(Outcome::Wontfix) => " · won't fix".to_owned(),
                Some(Outcome::Duplicate) => " · duplicate".to_owned(),
                Some(Outcome::Superseded) => " · superseded".to_owned(),
                Some(_) => " · other".to_owned(),
            };
            out.push(Recorded {
                at: t.updated_at,
                verb: "closed",
                what: format!("{}{how}", t.id),
            });
        }
        if let Some(c) = &t.claim
            && c.claimed_at >= since
        {
            out.push(Recorded {
                at: c.claimed_at,
                verb: "claimed",
                what: format!("{} by {}", t.id, c.agent),
            });
        }
        if let Some(b) = &t.blocked
            && b.since >= since
        {
            out.push(Recorded {
                at: b.since,
                verb: "blocked",
                what: format!("{} on {}", t.id, blocked_on(&b.on)),
            });
        }
    }
    out.retain(|r| until.is_none_or(|u| r.at < u));
    out.sort_by_key(|r| std::cmp::Reverse(r.at));
    out
}

fn blocked_on(on: &muster_api::Growing<BlockedOn>) -> &str {
    match on {
        muster_api::Growing::Known(BlockedOn::Person) => "a person",
        muster_api::Growing::Known(BlockedOn::Task) => "a task",
        muster_api::Growing::Known(BlockedOn::External) => "something external",
        muster_api::Growing::Known(_) => "something",
        muster_api::Growing::Unknown(s) => s.as_str(),
    }
}

fn checks(snapshot: &Snapshot) -> Vec<Check> {
    let mut out = vec![Check {
        name: "reachable".to_owned(),
        check: None,
        level: if snapshot.failure.is_none() && snapshot.answered_at.is_some() {
            CheckLevel::Ok
        } else {
            CheckLevel::Fail
        },
        detail: snapshot.status.as_ref().map_or_else(
            || "no answer".to_owned(),
            |s| format!("musterd {}, API v{}", s.server_version, s.api_version),
        ),
    }];
    if let (Some(status), Some(at)) = (&snapshot.status, snapshot.answered_at) {
        let skew = status.now.duration_since(at).abs();
        out.push(Check {
            name: "clock skew".to_owned(),
            check: None,
            level: if skew > CLOCK_SKEW_TOLERANCE {
                CheckLevel::Warn
            } else {
                CheckLevel::Ok
            },
            detail: format!("{} between this host and musterd", short(skew)),
        });
    }
    if let Some(doctor) = &snapshot.doctor {
        out.extend(doctor.checks.iter().map(|c| Check {
            name: check_name(&c.check),
            check: c.check.known().copied(),
            level: c.level,
            detail: c.detail.clone(),
        }));
    }
    out
}

/// A doctor check's name in words: `stale_claims` is "stale claims". `p7_copy`, whose
/// wire name carries one deployment's drive name, is "external copy".
pub fn check_name(check: &muster_api::Growing<muster_api::DoctorCheck>) -> String {
    let wire = match check {
        muster_api::Growing::Known(muster_api::DoctorCheck::P7Copy) => {
            return "external copy".to_owned();
        }
        muster_api::Growing::Known(c) => c.as_str(),
        muster_api::Growing::Unknown(s) => s.as_str(),
    };
    wire.replace('_', " ")
}

/// How many things need the human, the verb agreeing: `1 needs you`, `2 need you`.
pub fn need_you(n: usize) -> String {
    let verb = if n == 1 { "needs" } else { "need" };
    format!("{n} {verb} you")
}

fn vitals(snapshot: &Snapshot) -> Vitals {
    let Some(text) = snapshot.metrics.as_deref() else {
        return Vitals::default();
    };
    let s = Scrape::parse(text);
    let at = |name: &str| {
        s.sum(name)
            .and_then(|secs| Timestamp::from_second(secs_whole(secs)).ok())
    };
    let limits = s.by_label("muster_memory_limit_bytes", "process");
    let memory = s
        .by_label("muster_memory_working_set_bytes", "process")
        .into_iter()
        .map(|(p, used)| {
            let limit = limits.iter().find(|(q, _)| *q == p).map(|(_, l)| *l);
            (p, used, limit)
        })
        .collect();
    let sample = snapshot.sample();
    Vitals {
        read_p95_ms: sample.read_p95_ms,
        write_p95_ms: sample.write_p95_ms,
        memory,
        renewals: s.sum("muster_lease_renewals_total"),
        expiries: s.sum("muster_lease_expiries_total"),
        conflicts: s.sum("muster_store_conflicts_total"),
        deadline: s.sum("muster_store_deadline_exceeded_total"),
        requests: s.sum("muster_requests_total"),
        reaper_at: at("muster_reaper_last_success_timestamp_seconds"),
        export_at: at("muster_backup_last_export_timestamp_seconds"),
        restore_at: at("muster_backup_last_restore_test_timestamp_seconds"),
        notifier_lag_p95_s: s.quantile("muster_notifier_lag_seconds", "", &[], 0.95),
        notifier_lag_count: s.sum("muster_notifier_lag_seconds_count"),
        notices: s.by_label("muster_notices_total", "kind"),
        pushes: s.by_label("muster_pushes_total", "target"),
    }
}

/// Whole seconds of a gauge that holds a Unix time, rounded down.
fn secs_whole(secs: f64) -> i64 {
    // A Unix time in seconds fits an i64 many times over; a value past that is no
    // time at all, and parses as none.
    format!("{:.0}", secs.floor()).parse().unwrap_or(i64::MAX)
}

/// A duration, short: `2 s`, `26m`, `1h04m`, `3 d`.
pub fn short(d: SignedDuration) -> String {
    let secs = d.as_secs().abs();
    let sign = if d.is_negative() { "-" } else { "" };
    if secs < 60 {
        format!("{sign}{secs} s")
    } else if secs < 3600 {
        format!("{sign}{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{sign}{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{sign}{} d", secs / 86_400)
    }
}

#[cfg(test)]
mod tests {
    use super::{check_name, need_you, pr_named, prs_named, short};
    use jiff::SignedDuration;

    #[test]
    fn a_pull_request_is_named_by_pr_and_its_number() {
        assert_eq!(pr_named("opened PR #72; migration checked"), Some(72));
        assert_eq!(pr_named("pr#188 is ready"), Some(188));
        assert_eq!(pr_named("pr 188 is ready"), None);
        assert_eq!(pr_named("PR 2 days old, PR #7 is not"), Some(7));
        assert_eq!(pr_named("see https://github.com/o/r/pull/199."), Some(199));
        assert_eq!(pr_named("pull request 9 awaits"), None);
        assert_eq!(pr_named("Pull request #9 awaits audit"), Some(9));
        // The last one named wins.
        assert_eq!(pr_named("PR #71 merged, so PR #74 is next"), Some(74));
        // An issue's number, a word ending in "pr" and a number run into letters aren't.
        assert_eq!(pr_named("GitHub #193 and #194"), None);
        assert_eq!(pr_named("repr #3"), None);
        assert_eq!(pr_named("PR #12abc"), None);
        assert_eq!(pr_named("PR #"), None);
        assert_eq!(pr_named("ünïcödé PR #5"), Some(5));
        assert_eq!(
            prs_named("PR #462 is ready; it waits on pull/471 and PR #462's CI"),
            [462, 471, 462]
        );
    }

    #[test]
    fn the_verb_agrees_with_how_many_need_you() {
        assert_eq!(need_you(1), "1 needs you");
        assert_eq!(need_you(2), "2 need you");
        assert_eq!(need_you(15), "15 need you");
    }

    #[test]
    fn the_p7_copy_check_is_called_the_external_copy() {
        let check = muster_api::Growing::Known(muster_api::DoctorCheck::P7Copy);
        assert_eq!(check_name(&check), "external copy");
        let check = muster_api::Growing::Known(muster_api::DoctorCheck::RestoreTest);
        assert_eq!(check_name(&check), "restore test");
    }

    #[test]
    fn durations_read_short() {
        assert_eq!(short(SignedDuration::from_secs(2)), "2 s");
        assert_eq!(short(SignedDuration::from_mins(26)), "26m");
        assert_eq!(short(SignedDuration::from_mins(64)), "1h04m");
        assert_eq!(short(SignedDuration::from_hours(80)), "3 d");
    }
}

#[cfg(test)]
mod crew {
    use jiff::{SignedDuration, Timestamp};
    use muster_api::{AgentList, AgentView, Growing};
    use muster_core::{Agent, AgentKind, TaskId};

    use super::{Crew, Responder, SEEN_WITHIN, Yours, crew};
    use crate::snapshot::{Answer, Snapshot};

    fn now() -> Timestamp {
        "2026-12-08T17:42:08Z".parse().expect("a time")
    }

    fn view(id: &str, kind: AgentKind, seen: SignedDuration, launcher: Option<&str>) -> AgentView {
        AgentView::new(
            &Agent {
                id: id.parse().expect("an agent"),
                kind,
                model: None,
                launcher: launcher.map(str::to_owned),
                run: None,
                orchestrator: None,
                first_seen: now() - SignedDuration::from_hours(48),
                last_seen: now() - seen,
                retired_at: None,
            },
            Vec::new(),
        )
    }

    fn with(agents: Vec<AgentView>) -> Snapshot {
        let mut snapshot = Snapshot::empty(now());
        snapshot.agents = Some(Answer::Answered(AgentList { agents }));
        snapshot
    }

    /// A machine's reporter (`<machine>:muster-host`) reports every minute with no
    /// launcher: it is never the first responder, nor a worker.
    #[test]
    fn a_machines_reporter_is_not_the_first_responder() {
        let snapshot = with(vec![
            view(
                "mac:orch",
                AgentKind::Claude,
                SignedDuration::from_mins(5),
                None,
            ),
            view(
                "mac:muster-host",
                AgentKind::Other,
                SignedDuration::ZERO,
                None,
            ),
            view(
                "debian:muster-host",
                AgentKind::Other,
                SignedDuration::ZERO,
                None,
            ),
        ]);
        let Yours::Known(crew) = crew(&snapshot, now()) else {
            panic!("the list was read");
        };
        assert_eq!(
            crew.first_responder.map(|r| r.agent.to_string()),
            Some("mac:orch".to_owned())
        );
        assert_eq!(crew.idle_workers, 0);
    }

    #[test]
    fn idle_workers_are_live_launched_agents_that_hold_nothing() {
        let min = SignedDuration::from_mins;
        let mut holding = view("mac:w-2", AgentKind::Claude, min(1), Some("rex-agent"));
        holding.claims = vec!["uwb-1".parse::<TaskId>().expect("a task id")];
        let mut retired = view("mac:w-5", AgentKind::Claude, min(1), Some("rex-agent"));
        retired.retired_at = Some(now());
        let snapshot = with(vec![
            view("mac:w-1", AgentKind::Codex, min(2), Some("rex-agent")),
            holding,
            view(
                "mac:w-3",
                AgentKind::Claude,
                SEEN_WITHIN,
                Some("muster-run"),
            ),
            // Quiet too long, retired, a person or a view: none is an idle worker.
            view(
                "mac:w-4",
                AgentKind::Claude,
                SEEN_WITHIN + SignedDuration::from_secs(1),
                Some("rex-agent"),
            ),
            retired,
            view("mac:human", AgentKind::Human, min(0), Some("rex-agent")),
            view("mac:muster-ui", AgentKind::Other, min(0), Some("rex-agent")),
        ]);
        let Yours::Known(crew) = crew(&snapshot, now()) else {
            panic!("the list was read");
        };
        assert_eq!(crew.idle_workers, 2, "mac:w-1 and mac:w-3");
        assert_eq!(crew.first_responder, None, "every agent was launched");
    }

    #[test]
    fn the_first_responder_is_the_unlaunched_agent_seen_last() {
        let min = SignedDuration::from_mins;
        let mut newer = view("debian:orch", AgentKind::Codex, min(3), None);
        newer.kind = Growing::Unknown("gemini".to_owned());
        let snapshot = with(vec![
            view("mac:orch-ad", AgentKind::Claude, min(40), None),
            newer,
            // Seen later, but a person, a view or a worker.
            view("mac:human", AgentKind::Other, min(0), None),
            view("debian:you", AgentKind::Human, min(0), None),
            view("mac:muster-ui", AgentKind::Other, min(0), None),
            view("mac:w-1", AgentKind::Claude, min(0), Some("rex-agent")),
        ]);
        assert_eq!(
            crew(&snapshot, now()),
            Yours::Known(Crew {
                first_responder: Some(Responder {
                    agent: "debian:orch".parse().expect("an agent"),
                    kind: "gemini".to_owned(),
                    last_seen: now() - min(3),
                }),
                idle_workers: 1,
            })
        );
    }

    #[test]
    fn an_older_server_or_a_failed_read_says_so() {
        let mut snapshot = Snapshot::empty(now());
        assert_eq!(crew(&snapshot, now()), Yours::NotRead);
        snapshot.agents = Some(Answer::TooOld);
        assert_eq!(crew(&snapshot, now()), Yours::TooOld);
        snapshot.agents = Some(Answer::Failed("refused".to_owned()));
        assert_eq!(crew(&snapshot, now()), Yours::Failed("refused".to_owned()));
    }
}

#[cfg(test)]
mod drawn_at {
    use jiff::tz::TimeZone;
    use jiff::{SignedDuration, Timestamp};

    use super::{DrawnAt, LeaseLength, Model, STALE_AFTER};
    use crate::graphic::{Graphic, Tone};
    use crate::snapshot::Snapshot;

    /// The graphics step on the clock's minute, before the epoch too.
    #[test]
    fn a_live_views_graphics_are_drawn_at_the_clocks_minute() {
        let at = |s: &str| s.parse::<Timestamp>().unwrap();
        for (now, from, to) in [
            (
                "2026-12-08T17:42:08.5Z",
                "2026-12-08T17:42:00Z",
                "2026-12-08T17:43:00Z",
            ),
            (
                "2026-12-08T17:42:00Z",
                "2026-12-08T17:42:00Z",
                "2026-12-08T17:43:00Z",
            ),
            (
                "1969-12-31T23:59:59.5Z",
                "1969-12-31T23:59:00Z",
                "1970-01-01T00:00:00Z",
            ),
        ] {
            let drawn_at = DrawnAt::minute_of(at(now));
            assert_eq!((drawn_at.from, drawn_at.to), (at(from), at(to)), "{now}");
        }
        let last = DrawnAt::minute_of(Timestamp::MAX);
        assert_eq!(last, DrawnAt::exactly(Timestamp::MAX));
    }

    /// A ring steps when the clock's minute does, never shows less than is left, and is
    /// empty as soon as the lease has run out, not at the next minute.
    #[test]
    fn a_ring_steps_once_a_minute_and_empties_when_the_lease_ends() {
        let taken_at: Timestamp = "2026-12-08T17:42:08Z".parse().unwrap();
        let snapshot = Snapshot::empty(taken_at);
        let minute = DrawnAt::minute_of(taken_at).from;
        let until = minute + SignedDuration::from_secs(5 * 60 + 30);
        let length = LeaseLength {
            length: SignedDuration::from_mins(10),
            assumed: false,
        };
        let left = |second: i64| {
            let now = minute + SignedDuration::from_secs(second);
            let drawn_at = DrawnAt::minute_of(now);
            let m = Model::drawn(&snapshot, now, drawn_at, TimeZone::UTC, STALE_AFTER);
            let left = until.duration_since(now);
            match m.ring(length, left, Tone::Calm) {
                Graphic::Lease { left, .. } => left,
                other => panic!("not a ring: {other:?}"),
            }
        };
        let share = |seconds: f64| seconds / 600.0;
        for (second, seconds) in [
            (0, 330.0),
            (1, 330.0),
            (59, 330.0),
            (60, 270.0),
            (119, 270.0),
            (300, 30.0),
            (329, 30.0),
            (330, 0.0),
            (400, 0.0),
        ] {
            let got = left(second);
            assert!((got - share(seconds)).abs() < 1e-9, "{second}: {got}");
        }
    }
}
