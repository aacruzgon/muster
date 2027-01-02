//! Notices: what an agent is told, kept in its inbox, and how it may have them pushed
//! (docs/notices.md, ADR 0006).

use core::fmt;
use core::str::FromStr;

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::ids::{AgentId, EventId, TaskId};
use crate::note::readable;

/// What an agent can be told: one set for the holder's kinds and the subscribers', which
/// grows in `/v1` (docs/versioning.md). Readiness is computed, not an event, so "became
/// ready" is a notice of its own, found by the notifier (ADR 0004).
///
/// The order is the wire order of a subscription's notices, which list the four default
/// kinds first, as they always have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum NoticeKind {
    /// To subscribers: a task became ready: its last blocker closed, a deferral ended, or
    /// it was unblocked, reopened or created ready.
    Ready,
    /// To subscribers: a task was blocked.
    Blocked,
    /// To subscribers: a task was closed.
    Closed,
    /// To the holder and to subscribers: the claim ended as `expired`.
    Expired,
    /// To subscribers that name it: a task in the project was claimed, fresh or over an
    /// expired claim.
    Claimed,
    /// To subscribers that name it: a check of `muster doctor` changed level. It names no
    /// task.
    Health,
    /// To the holder: the lease has less than `[leases] warn_before` left.
    LeaseExpiring,
    /// To the holder: an agent other than the holder ended the claim.
    TakenBack,
    /// To the holder: another agent added a note to the task.
    NoteAdded,
    /// To subscribers that name it: a run passed, failed, was reset, breached, detached or
    /// abandoned. To the holder too when it passed a `check` step.
    Step,
    /// To the agent a decision is addressed to; for one to a person, to subscribers that name
    /// it: it was raised, or a run reached its `decision` step with it open.
    Decision,
    /// To the asker: its decision was answered.
    Answered,
    /// To the holder: the run went back to its `work` step, or made void the round of the
    /// spawned task it holds.
    SentBack,
    /// To subscribers that name it: a write changed the project's plan. Its task is the
    /// roadmap's root, and one write makes one, however many tasks it moved.
    Plan,
    /// To subscribers that name it: somebody commented on the task's pull request. What it says
    /// is one of two fixed texts, for a person who can write to the repository and for anybody
    /// else, never anything that a commenter chose.
    Comment,
}

impl NoticeKind {
    /// Every kind, in the order docs/notices.md lists them.
    pub const ALL: [Self; 15] = [
        Self::LeaseExpiring,
        Self::TakenBack,
        Self::Expired,
        Self::NoteAdded,
        Self::Ready,
        Self::Blocked,
        Self::Closed,
        Self::Claimed,
        Self::Health,
        Self::Step,
        Self::Decision,
        Self::Answered,
        Self::SentBack,
        Self::Plan,
        Self::Comment,
    ];
    /// What a subscription asks for when it names no kind: every subscriber kind but
    /// `claimed` and `health`, which a subscription names only on purpose.
    pub const DEFAULT: [Self; 4] = [Self::Ready, Self::Blocked, Self::Closed, Self::Expired];
    /// The kinds a subscription may name.
    pub const SUBSCRIBER: [Self; 10] = [
        Self::Ready,
        Self::Blocked,
        Self::Closed,
        Self::Expired,
        Self::Claimed,
        Self::Health,
        Self::Step,
        Self::Decision,
        Self::Plan,
        Self::Comment,
    ];
    /// The kinds the holder of a claim is sent, with no subscription.
    pub const HOLDER: [Self; 5] = [
        Self::LeaseExpiring,
        Self::TakenBack,
        Self::Expired,
        Self::NoteAdded,
        Self::SentBack,
    ];

    /// Whether a subscription may name this kind. The holder-only kinds follow the claim
    /// and can't be subscribed to.
    pub const fn subscribable(self) -> bool {
        !matches!(
            self,
            Self::LeaseExpiring
                | Self::TakenBack
                | Self::NoteAdded
                | Self::Answered
                | Self::SentBack
        )
    }

    /// Whether a notice of this kind names a task: all but `health`.
    pub const fn names_a_task(self) -> bool {
        !matches!(self, Self::Health)
    }

    /// Whether a notice of this kind may say more than its kind does ([`NoticeDetail`]).
    pub const fn takes_a_detail(self) -> bool {
        matches!(
            self,
            Self::Step
                | Self::Decision
                | Self::Answered
                | Self::SentBack
                | Self::Plan
                | Self::Comment
        )
    }

    /// The wire name, such as `lease_expiring`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Blocked => "blocked",
            Self::Closed => "closed",
            Self::Expired => "expired",
            Self::Claimed => "claimed",
            Self::Health => "health",
            Self::LeaseExpiring => "lease_expiring",
            Self::TakenBack => "taken_back",
            Self::NoteAdded => "note_added",
            Self::Step => "step",
            Self::Decision => "decision",
            Self::Answered => "answered",
            Self::SentBack => "sent_back",
            Self::Plan => "plan",
            Self::Comment => "comment",
        }
    }
}

impl fmt::Display for NoticeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A subscription named a kind only a claim's holder is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{0} is sent to a claim's holder and can't be subscribed to")]
pub struct HolderOnly(pub NoticeKind);

/// A notice's number: its place in `counter:notices`, from 1, so each agent's notices are
/// numbered in the order they were written. As a read position, [`NoticeNumber::NONE`]
/// says nothing was read yet.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct NoticeNumber(u64);

impl NoticeNumber {
    /// No notice: the read position of an agent that has read none.
    pub const NONE: Self = Self(0);
    /// The first number a notice gets.
    pub const FIRST: Self = Self(1);

    /// Wraps a number.
    pub const fn new(n: u64) -> Self {
        Self(n)
    }

    /// The number.
    pub const fn get(self) -> u64 {
        self.0
    }

    /// The number after this one, or `None` past `u64::MAX`.
    #[must_use]
    pub fn next(self) -> Option<Self> {
        self.0.checked_add(1).map(Self)
    }
}

impl fmt::Display for NoticeNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// The level of a `muster doctor` check, as a `health` notice records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthLevel {
    /// Healthy.
    Ok,
    /// Worth a look.
    Warn,
    /// Broken.
    Fail,
}

/// What a `health` notice records: a check that changed level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthChange {
    /// The check, by its wire name, such as `notifier_lag` (`muster_api::DoctorCheck`).
    pub check: String,
    /// Its new level.
    pub level: HealthLevel,
    /// The level it left.
    pub was: HealthLevel,
    /// What the check found, in words.
    pub detail: String,
}

/// What a run's, a decision's or a plan's notice says after its task, such as `pr: ci → audit
/// (head 3f2a1c9)`: one line, at most [`NoticeDetail::MAX_CHARS`] characters. It can quote what an
/// agent wrote (a reason, a question, an answer), so runs of whitespace become one space, other
/// control characters go, and what wouldn't be seen or turns text round is written out
/// ([`readable`]); longer text ends with `…`, and the whole of it is in the task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub struct NoticeDetail(String);

impl NoticeDetail {
    /// The most characters. A `rex` push of 100 notices is one argument, of at most 128 KiB on
    /// Linux: at four bytes a character this leaves 500 bytes of each line for the rest.
    pub const MAX_CHARS: usize = 200;

    /// `text` as a notice shows it.
    pub fn new(text: &str) -> Self {
        // Before the cut, since a character written out is longer.
        Self(cut(readable(&flat(text)).into_owned()))
    }

    /// The line.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// `text` on one line of at most [`NoticeDetail::MAX_CHARS`] characters, as a detail is, but with
/// no character written out: for what a program reads, such as a terminal's own report.
#[must_use]
pub fn short_line(text: &str) -> String {
    cut(flat(text))
}

/// `text` with each run of whitespace one space and every other control character gone.
fn flat(text: &str) -> String {
    let mut line = String::new();
    for word in text.split_whitespace() {
        let start = line.len();
        if start > 0 {
            line.push(' ');
        }
        let bare = line.len();
        line.extend(word.chars().filter(|c| !c.is_control()));
        if line.len() == bare {
            line.truncate(start);
        }
    }
    line
}

/// `line` in at most [`NoticeDetail::MAX_CHARS`] characters, `…` where it was cut.
fn cut(line: String) -> String {
    if line.chars().count() <= NoticeDetail::MAX_CHARS {
        return line;
    }
    let mut short: String = line.chars().take(NoticeDetail::MAX_CHARS - 1).collect();
    // No half of a character that was written out: the longest is `\u{10ffff}`.
    if let Some(at) = short.rfind('\\') {
        let tail = &short[at..];
        let begun = tail.starts_with("\\u{") || "\\u{".starts_with(tail);
        if begun && !tail.contains('}') && tail.len() < 10 {
            short.truncate(at);
        }
    }
    // What joined an emoji to a part that is cut off: read back, it would be written out.
    short.truncate(short.trim_end_matches(['\u{200d}', '\u{fe0f}']).len());
    short.push('…');
    short
}

impl From<String> for NoticeDetail {
    fn from(text: String) -> Self {
        Self::new(&text)
    }
}

impl From<NoticeDetail> for String {
    fn from(detail: NoticeDetail) -> Self {
        detail.0
    }
}

/// A notice to be written into its recipient's inbox: everything but its number, which
/// the store gives it from `counter:notices` as it writes it.
///
/// `source` names what the notice is about, so a repeat of it is found and not written
/// again (docs/notices.md, "The inbox"): the event's id; for `lease_expiring`, the lease
/// end it warns of (the claim's `lease_until`); for a deferral's `ready`, the deferral's
/// end; for the `ready` of a start with no cursor, the task's revision, `rev:7`; for
/// `health`, the check and the instant of the pass that saw the change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewNotice {
    /// The recipient.
    pub agent: AgentId,
    /// What it tells.
    pub kind: NoticeKind,
    /// The task it concerns; none only for `health`.
    pub task: Option<TaskId>,
    /// The event it came from, if one did: none for `lease_expiring`, for a `ready` found
    /// when a deferral ended or by the scan at a start with no cursor, and for `health`.
    pub event: Option<EventId>,
    /// What it is about, which makes it written once.
    pub source: String,
    /// When it was made, by `musterd`'s clock.
    pub created_at: Timestamp,
    /// For `health` only: the change.
    pub health: Option<HealthChange>,
    /// For `step`, `decision`, `answered`, `sent_back`, `plan` and `comment` only: what it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<NoticeDetail>,
}

/// A notice whose fields don't agree with its kind: a bug in what made it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum NoticeShape {
    /// A notice of a kind that names a task names none.
    #[error("a {0} notice names no task")]
    NoTask(NoticeKind),
    /// A `health` notice names a task.
    #[error("a health notice names a task")]
    HealthWithTask,
    /// A `health` notice has no change, or another kind has one.
    #[error("a {0} notice's health change is missing or out of place")]
    Health(NoticeKind),
    /// A notice of a kind that isn't a run's, a decision's, a plan's or a comment's has a detail.
    #[error("a {0} notice has a detail")]
    Detail(NoticeKind),
}

impl NewNotice {
    /// Checks that the fields agree with the kind: a task exactly when the kind names
    /// one, a health change exactly for `health`, and a detail only for a run's, a
    /// decision's, a plan's or a comment's kinds.
    ///
    /// # Errors
    /// The first disagreement.
    pub const fn check(&self) -> Result<(), NoticeShape> {
        let health = matches!(self.kind, NoticeKind::Health);
        if health != self.health.is_some() {
            return Err(NoticeShape::Health(self.kind));
        }
        if self.detail.is_some() && !self.kind.takes_a_detail() {
            return Err(NoticeShape::Detail(self.kind));
        }
        match (self.kind.names_a_task(), self.task.is_some()) {
            (true, false) => Err(NoticeShape::NoTask(self.kind)),
            (false, true) => Err(NoticeShape::HealthWithTask),
            _ => Ok(()),
        }
    }

    /// The notice, numbered.
    #[must_use]
    pub fn numbered(self, number: NoticeNumber) -> Notice {
        Notice {
            agent: self.agent,
            number,
            kind: self.kind,
            task: self.task,
            event: self.event,
            source: self.source,
            created_at: self.created_at,
            health: self.health,
            detail: self.detail,
        }
    }
}

/// A notice in an inbox: `notice:[agent, number]` (docs/data-model.md).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    /// The recipient.
    pub agent: AgentId,
    /// Its number.
    pub number: NoticeNumber,
    /// What it tells.
    pub kind: NoticeKind,
    /// The task it concerns; none only for `health`.
    pub task: Option<TaskId>,
    /// The event it came from, if one did ([`NewNotice::event`]).
    pub event: Option<EventId>,
    /// What it is about ([`NewNotice::source`]).
    pub source: String,
    /// When it was made, by `musterd`'s clock.
    pub created_at: Timestamp,
    /// For `health` only: the change.
    pub health: Option<HealthChange>,
    /// For `step`, `decision`, `answered`, `sent_back`, `plan` and `comment` only: what it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<NoticeDetail>,
}

/// The most notices one read of an inbox answers (docs/notices.md, "Fetching").
pub const INBOX_PAGE: u32 = 100;

/// How long a read of an empty inbox may wait for its first notice: humantime text such
/// as `30s` on the wire, from nothing to [`InboxWait::MAX`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct InboxWait(SignedDuration);

/// A wait that can't be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum InboxWaitError {
    /// The text isn't a duration.
    #[error("wait isn't a duration such as 30s")]
    NotADuration,
    /// Negative.
    #[error("wait is negative")]
    Negative,
    /// Longer than [`InboxWait::MAX`].
    #[error("wait is longer than 60s")]
    TooLong,
}

impl InboxWait {
    /// The longest wait.
    pub const MAX: SignedDuration = SignedDuration::from_secs(60);

    /// Checks a duration against the bounds.
    ///
    /// # Errors
    /// When it is negative or longer than [`InboxWait::MAX`].
    pub fn new(d: SignedDuration) -> Result<Self, InboxWaitError> {
        if d.is_negative() {
            Err(InboxWaitError::Negative)
        } else if d > Self::MAX {
            Err(InboxWaitError::TooLong)
        } else {
            Ok(Self(d))
        }
    }

    /// The duration.
    pub const fn get(self) -> SignedDuration {
        self.0
    }
}

impl FromStr for InboxWait {
    type Err = InboxWaitError;
    fn from_str(s: &str) -> Result<Self, InboxWaitError> {
        Self::new(s.parse().map_err(|_| InboxWaitError::NotADuration)?)
    }
}

impl TryFrom<String> for InboxWait {
    type Error = InboxWaitError;
    fn try_from(s: String) -> Result<Self, InboxWaitError> {
        s.parse()
    }
}

impl From<InboxWait> for String {
    fn from(w: InboxWait) -> Self {
        w.to_string()
    }
}

impl fmt::Display for InboxWait {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

/// The name of a webhook `musterd.toml` defines (`[push.webhook.<name>]`): 1 to 64 ASCII
/// letters, digits, `-` and `_`, the characters of a bare TOML key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WebhookName(String);

impl WebhookName {
    /// The longest name.
    pub const MAX_LEN: usize = 64;

    /// The name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for WebhookName {
    type Err = PushTargetError;
    fn from_str(s: &str) -> Result<Self, PushTargetError> {
        let ok = !s.is_empty()
            && s.len() <= Self::MAX_LEN
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if ok {
            Ok(Self(s.to_owned()))
        } else {
            Err(PushTargetError::BadWebhookName)
        }
    }
}

impl fmt::Display for WebhookName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where an agent's notices are pushed, besides its inbox: `rex` or `webhook:<name>` on
/// the wire. A growing set in `/v1` (docs/versioning.md).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
#[non_exhaustive]
pub enum PushTarget {
    /// `musterd` runs `rex-agent tell` to the agent itself.
    Rex,
    /// `musterd` posts to a webhook its own config defines, by name.
    Webhook(WebhookName),
}

/// Text that isn't a push target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PushTargetError {
    /// Neither `rex` nor `webhook:<name>`.
    #[error("a push target is rex or webhook:<name>")]
    Unknown,
    /// A webhook's name isn't 1 to 64 ASCII letters, digits, `-` and `_`.
    #[error("a webhook's name is 1 to 64 ASCII letters, digits, - and _")]
    BadWebhookName,
}

impl FromStr for PushTarget {
    type Err = PushTargetError;
    fn from_str(s: &str) -> Result<Self, PushTargetError> {
        match s.split_once(':') {
            None if s == "rex" => Ok(Self::Rex),
            Some(("webhook", name)) => Ok(Self::Webhook(name.parse()?)),
            _ => Err(PushTargetError::Unknown),
        }
    }
}

impl TryFrom<String> for PushTarget {
    type Error = PushTargetError;
    fn try_from(s: String) -> Result<Self, PushTargetError> {
        s.parse()
    }
}

impl From<PushTarget> for String {
    fn from(t: PushTarget) -> Self {
        t.to_string()
    }
}

impl fmt::Display for PushTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rex => f.write_str("rex"),
            Self::Webhook(name) => write!(f, "webhook:{name}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_have_their_wire_names_and_their_recipients() {
        for kind in NoticeKind::ALL {
            assert_eq!(
                serde_json::to_value(kind).unwrap(),
                serde_json::json!(kind.as_str())
            );
            assert_eq!(kind.to_string(), kind.as_str());
            assert_eq!(
                kind.subscribable(),
                NoticeKind::SUBSCRIBER.contains(&kind),
                "{kind}"
            );
            // Answered goes directly to the asker.
            assert!(
                NoticeKind::HOLDER.contains(&kind)
                    || kind.subscribable()
                    || kind == NoticeKind::Answered,
                "{kind}"
            );
        }
        assert!(
            NoticeKind::DEFAULT
                .iter()
                .all(|k| NoticeKind::SUBSCRIBER.contains(k))
        );
        assert!(!NoticeKind::DEFAULT.contains(&NoticeKind::Claimed));
        assert!(!NoticeKind::DEFAULT.contains(&NoticeKind::Health));
        assert_eq!(
            NoticeKind::ALL
                .iter()
                .filter(|k| !k.names_a_task())
                .collect::<Vec<_>>(),
            [&NoticeKind::Health]
        );
    }

    fn notice(kind: NoticeKind) -> NewNotice {
        NewNotice {
            agent: "mac:w1".parse().unwrap(),
            kind,
            task: Some("uwb-1".parse().unwrap()),
            event: None,
            source: "x".into(),
            created_at: Timestamp::UNIX_EPOCH,
            health: None,
            detail: None,
        }
    }

    #[test]
    fn a_notice_names_a_task_unless_it_is_health_which_holds_its_change() {
        assert_eq!(notice(NoticeKind::Ready).check(), Ok(()));
        let mut untasked = notice(NoticeKind::LeaseExpiring);
        untasked.task = None;
        assert_eq!(
            untasked.check(),
            Err(NoticeShape::NoTask(NoticeKind::LeaseExpiring))
        );
        let change = HealthChange {
            check: "notifier_lag".into(),
            level: HealthLevel::Warn,
            was: HealthLevel::Ok,
            detail: "p95 22 s (120 notices)".into(),
        };
        let mut health = notice(NoticeKind::Health);
        health.health = Some(change.clone());
        assert_eq!(health.check(), Err(NoticeShape::HealthWithTask));
        health.task = None;
        assert_eq!(health.check(), Ok(()));
        health.health = None;
        assert_eq!(health.check(), Err(NoticeShape::Health(NoticeKind::Health)));
        let mut ready = notice(NoticeKind::Ready);
        ready.health = Some(change);
        assert_eq!(ready.check(), Err(NoticeShape::Health(NoticeKind::Ready)));
        for kind in NoticeKind::ALL {
            let mut detailed = notice(kind);
            detailed.detail = Some(NoticeDetail::new("pr: ci → audit"));
            let run = [
                NoticeKind::Step,
                NoticeKind::Decision,
                NoticeKind::Answered,
                NoticeKind::SentBack,
                NoticeKind::Plan,
                NoticeKind::Comment,
            ];
            match kind {
                NoticeKind::Health => {}
                _ if run.contains(&kind) => assert_eq!(detailed.check(), Ok(()), "{kind}"),
                _ => assert_eq!(detailed.check(), Err(NoticeShape::Detail(kind))),
            }
        }
        let numbered = notice(NoticeKind::Ready).numbered(NoticeNumber::new(7));
        assert_eq!(numbered.number.get(), 7);
        assert_eq!(numbered.kind, NoticeKind::Ready);
    }

    #[test]
    fn a_detail_is_one_line_of_at_most_200_characters() {
        let of = |text: &str| NoticeDetail::new(text).as_str().to_owned();
        assert_eq!(
            of("  ship\n\tit?\u{1b}[31m \u{7} now\r\n"),
            "ship it?[31m now"
        );
        let full = "é".repeat(200);
        assert_eq!(of(&full), full);
        assert_eq!(of(&format!("{full}é")), format!("{}…", "é".repeat(199)));
        // As stored and read back.
        let long = NoticeDetail::new(&"a b\n".repeat(200));
        assert_eq!(NoticeDetail::new(long.as_str()), long);
        assert_eq!(String::from(long.clone()), long.as_str());
    }

    /// A push puts a detail into an agent's session.
    #[test]
    fn a_detail_writes_out_what_hides_in_it_and_still_fits_a_push() {
        let of = |text: &str| NoticeDetail::new(text).as_str().to_owned();
        assert_eq!(
            of("drop \u{202e}it\u{200b}? \u{26a0}\u{fe0f} \u{1b}ok"),
            "drop \\u{202e}it\\u{200b}? \u{26a0}\u{fe0f} ok"
        );
        // Written out, a character is up to ten, and the cut leaves none of them half.
        let long = of(&"\u{202e}".repeat(200));
        assert_eq!(long, format!("{}…", "\\u{202e}".repeat(24)));
        for before in 180..=200 {
            let long = of(&format!("{}\u{10ffff} and more", "a".repeat(before)));
            assert!(long.chars().count() <= NoticeDetail::MAX_CHARS, "{long}");
            assert!(!long.replace("\\u{10ffff}", "").contains('\\'), "{long}");
        }
    }

    /// The store reads a detail back through the same rule, so what was cut has to stay as it is,
    /// wherever in an emoji the cut fell.
    #[test]
    fn a_detail_that_was_cut_is_read_back_as_it_was_written() {
        for emoji in [
            "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}",
            "\u{1f3f3}\u{fe0f}\u{200d}\u{1f308}",
            "1\u{fe0f}\u{20e3}",
        ] {
            for before in 190..=200 {
                let text = format!("{}{emoji} and more", "a".repeat(before));
                let detail = NoticeDetail::new(&text);
                assert_eq!(NoticeDetail::new(detail.as_str()), detail, "{before}");
            }
        }
    }

    #[test]
    fn a_webhooks_name_is_the_text_it_was_read_from() {
        let name: WebhookName = "a_b-9".parse().unwrap();
        assert_eq!(name.as_str(), "a_b-9");
        assert_eq!(name.to_string(), "a_b-9");
    }

    #[test]
    fn a_push_target_is_rex_or_a_named_webhook() {
        for text in [
            "rex",
            "webhook:ops",
            "webhook:a_b-9",
            &format!("webhook:{}", "w".repeat(64)),
        ] {
            let target: PushTarget = text.parse().unwrap();
            assert_eq!(target.to_string(), text);
            assert_eq!(
                serde_json::from_value::<PushTarget>(serde_json::json!(text)).unwrap(),
                target
            );
            assert_eq!(
                serde_json::to_value(&target).unwrap(),
                serde_json::json!(text)
            );
        }
        for (text, why) in [
            ("", PushTargetError::Unknown),
            ("Rex", PushTargetError::Unknown),
            ("rex:me", PushTargetError::Unknown),
            ("slack", PushTargetError::Unknown),
            ("webhook", PushTargetError::Unknown),
            ("webhook:", PushTargetError::BadWebhookName),
            ("webhook:a b", PushTargetError::BadWebhookName),
            ("webhook:a.b", PushTargetError::BadWebhookName),
            ("webhook:a:b", PushTargetError::BadWebhookName),
            (
                &format!("webhook:{}", "w".repeat(65)),
                PushTargetError::BadWebhookName,
            ),
        ] {
            assert_eq!(text.parse::<PushTarget>(), Err(why), "{text:?}");
        }
    }

    #[test]
    fn a_wait_is_humantime_text_up_to_a_minute() {
        let w: InboxWait = "30s".parse().unwrap();
        assert_eq!(w.get(), SignedDuration::from_secs(30));
        assert_eq!(serde_json::to_value(w).unwrap(), serde_json::json!("30s"));
        assert_eq!(
            serde_json::from_value::<InboxWait>(serde_json::json!("1m"))
                .unwrap()
                .get(),
            InboxWait::MAX
        );
        assert_eq!(
            "0s".parse::<InboxWait>().map(InboxWait::get),
            Ok(SignedDuration::ZERO)
        );
        assert_eq!("61s".parse::<InboxWait>(), Err(InboxWaitError::TooLong));
        assert_eq!("-1s".parse::<InboxWait>(), Err(InboxWaitError::Negative));
        assert_eq!(
            "soon".parse::<InboxWait>(),
            Err(InboxWaitError::NotADuration)
        );
    }

    #[test]
    fn numbers_count_from_one_and_none_is_nothing_read() {
        assert!(NoticeNumber::NONE < NoticeNumber::FIRST);
        assert_eq!(NoticeNumber::NONE.next(), Some(NoticeNumber::FIRST));
        assert_eq!(NoticeNumber::new(u64::MAX).next(), None);
        assert_eq!(serde_json::to_value(NoticeNumber::new(1843)).unwrap(), 1843);
        assert_eq!(NoticeNumber::new(1843).to_string(), "1843");
    }
}
