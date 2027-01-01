//! The notifier's rules (docs/notices.md, ADR 0004 and 0006), sans I/O: who is told about an
//! event, the notices a scan finds, the line each notice is shown as, and the batching of
//! pushes per recipient. `musterd` reads the facts (the change feed, the tasks, the
//! subscriptions), asks these functions, and writes what they answer.

use std::collections::{BTreeMap, BTreeSet};

use jiff::{SignedDuration, Timestamp};

use crate::event::{Actor, EventVerb, HistoryEntry};
use crate::ids::{AgentId, EventId, ProjectKey, TaskId};
use crate::note::NoteKind;
use crate::notice::{HealthLevel, NewNotice, Notice, NoticeDetail, NoticeKind};
use crate::subscription::Subscription;
use crate::task::{BlockedOn, Claim, Revision};

/// The agent of the claim an event's `before` or `after` snapshot records (`claim.agent`),
/// if it records one that parses.
pub fn snapshot_holder(snapshot: Option<&serde_json::Value>) -> Option<AgentId> {
    snapshot?.get("claim")?.get("agent")?.as_str()?.parse().ok()
}

/// What a `blocked` event's `after` snapshot says the task waits on, if it says.
pub fn snapshot_blocked_on(snapshot: Option<&serde_json::Value>) -> Option<BlockedOn> {
    serde_json::from_value(snapshot?.get("blocked")?.get("on")?.clone()).ok()
}

/// The kind of the note that a `note_added` event's `after` snapshot records, if this build
/// knows it.
pub fn snapshot_note_kind(snapshot: Option<&serde_json::Value>) -> Option<NoteKind> {
    serde_json::from_value(snapshot?.get("kind")?.clone()).ok()
}

/// What a `comment` notice says of a note of this kind: one of two fixed texts, with nothing in
/// them that a commenter chose. None for a note that is nobody's comment.
const fn comment_text(kind: NoteKind) -> Option<&'static str> {
    match kind {
        NoteKind::Comment => Some("a person commented on the pull request"),
        NoteKind::Outside => Some("somebody from outside commented, for a person to read"),
        NoteKind::Progress | NoteKind::Finding | NoteKind::Question | NoteKind::Report => None,
    }
}

/// The agents a subscriber notice of `kind` about a task in `project` goes to: each agent
/// with a live subscription (no expiry, or one after `now`) that names `kind`, for that
/// project or every project, once however many of its subscriptions match. A `health`
/// notice belongs to no project, so `project` is `None` and every subscription naming
/// `health` matches.
pub fn subscribers(
    subscriptions: &[Subscription],
    project: Option<&ProjectKey>,
    kind: NoticeKind,
    now: Timestamp,
) -> BTreeSet<AgentId> {
    subscriptions
        .iter()
        .filter(|s| s.expires_at.is_none_or(|t| t > now))
        .filter(|s| s.notices.contains(&kind))
        .filter(|s| {
            kind == NoticeKind::Health || s.project.is_none() || s.project.as_ref() == project
        })
        .map(|s| s.agent.clone())
        .collect()
}

/// What the notifier knows of one event besides the event itself.
#[derive(Debug, Clone, Copy)]
pub struct EventFacts<'a> {
    /// The event, as the change feed gave it.
    pub entry: &'a HistoryEntry,
    /// The holder of the task's claim when the event's commit began: from the `before` of
    /// an event of the same commit that ended the claim, or else the task's live claim.
    pub holder: Option<&'a AgentId>,
    /// Whether the task the event concerns is ready now, for the verbs that can make a task
    /// ready on their own (`created`, `unblocked`, `reopened`). Read only when a live
    /// subscription would hear a `ready` for the task's project; `false` when it wasn't read.
    pub ready: bool,
}

/// The source of a notice that came from an event: the event's id.
pub fn event_source(event: &EventId) -> String {
    event.as_str().to_owned()
}

/// The source of a `lease_expiring` notice: the lease end it warns of, so a later pass of the
/// reaper finds the same lease and writes nothing, and a lease renewed and left to run out
/// again warns again.
pub fn lease_source(lease_until: Timestamp) -> String {
    lease_until.to_string()
}

/// The source of the `ready` a deferral's end makes: `defer:` and the deferral's end.
pub fn deferral_source(until: Timestamp) -> String {
    format!("defer:{until}")
}

/// The source of the `ready` the scan at a start with no cursor finds: the task's revision,
/// which changes whenever the task stops being ready.
pub fn revision_source(rev: Revision) -> String {
    format!("rev:{}", rev.get())
}

/// The notices one event makes (docs/notices.md, "Notice kinds"), each recipient told once
/// of each kind, in recipient order, created at `now`:
///
/// - the holder whose claim the event ended: `expired` for an expiry; `taken_back` for a
///   release, close or block made by another agent;
/// - the holder of the claim the commit began with: `note_added` for another agent's note, but
///   not for one from outside;
/// - subscribers: `claimed`, `expired`, `blocked`, `closed`, `ready` for a task created,
///   unblocked or reopened that is ready now ([`EventFacts::ready`]), and `comment` for a note
///   of what a person or somebody from outside wrote on the pull request. The holder has its
///   `note_added` for a person's, and no `comment` beside it.
///
/// A `ready` for the tasks a close leaves ready is [`ready_notices`]'s, since those are other
/// tasks. A run's and a decision's events have their own rules, [`crate::run_notices`] and
/// [`crate::decision_notices`]. An event that concerns no task makes none.
pub fn event_notices(
    facts: &EventFacts<'_>,
    subscriptions: &[Subscription],
    now: Timestamp,
) -> Vec<NewNotice> {
    let entry = facts.entry;
    let Some(task) = entry.task.as_ref().map(|t| &t.id) else {
        return Vec::new();
    };
    let by = |agent: &AgentId| matches!(&entry.actor, Actor::Agent(a) if a == agent);
    let mut told: BTreeSet<(AgentId, NoticeKind)> = BTreeSet::new();
    let ended = snapshot_holder(entry.before.as_ref());
    let note = match entry.verb {
        EventVerb::NoteAdded => snapshot_note_kind(entry.after.as_ref()),
        _ => None,
    };
    let comment = note.and_then(comment_text);
    match entry.verb {
        EventVerb::Expired => {
            if let Some(holder) = ended {
                told.insert((holder, NoticeKind::Expired));
            }
        }
        EventVerb::Released | EventVerb::Closed | EventVerb::Blocked => {
            if let Some(holder) = ended.filter(|h| !by(h)) {
                told.insert((holder, NoticeKind::TakenBack));
            }
        }
        EventVerb::NoteAdded if note != Some(NoteKind::Outside) => {
            // The report a run's end keeps as a note is its author's, whoever passed the step.
            let author = entry.after.as_ref().and_then(|after| after.get("author"));
            let wrote = |h: &AgentId| author.and_then(|a| a.as_str()) == Some(&h.to_string());
            if let Some(holder) = facts.holder.filter(|h| !by(h) && !wrote(h)) {
                told.insert((holder.clone(), NoticeKind::NoteAdded));
            }
        }
        _ => {}
    }
    let subscriber_kind = match entry.verb {
        EventVerb::Claimed => Some(NoticeKind::Claimed),
        EventVerb::Expired => Some(NoticeKind::Expired),
        EventVerb::Blocked => Some(NoticeKind::Blocked),
        EventVerb::Closed => Some(NoticeKind::Closed),
        EventVerb::Created | EventVerb::Unblocked | EventVerb::Reopened if facts.ready => {
            Some(NoticeKind::Ready)
        }
        EventVerb::NoteAdded => comment.map(|_| NoticeKind::Comment),
        _ => None,
    };
    if let Some(kind) = subscriber_kind {
        for agent in subscribers(subscriptions, Some(&task.project), kind, now) {
            let has_note_added = note == Some(NoteKind::Comment) && facts.holder == Some(&agent);
            if !has_note_added || kind == NoticeKind::Comment {
                told.insert((agent, kind));
            }
        }
    }
    told.into_iter()
        .map(|(agent, kind)| NewNotice {
            agent,
            kind,
            task: Some(task.clone()),
            event: Some(entry.id.clone()),
            source: event_source(&entry.id),
            created_at: now,
            health: None,
            detail: comment
                .filter(|_| kind == NoticeKind::Comment)
                .map(NoticeDetail::new),
        })
        .collect()
}

/// The `ready` notices for a task that became ready, to every subscriber that names `ready`
/// for its project or every project: from an event (another task's close), from a deferral's
/// end, or from the scan at a start with no cursor, each with its `source`.
pub fn ready_notices(
    task: &TaskId,
    event: Option<&EventId>,
    source: &str,
    subscriptions: &[Subscription],
    now: Timestamp,
) -> Vec<NewNotice> {
    subscribers(subscriptions, Some(&task.project), NoticeKind::Ready, now)
        .into_iter()
        .map(|agent| NewNotice {
            agent,
            kind: NoticeKind::Ready,
            task: Some(task.clone()),
            event: event.cloned(),
            source: source.to_owned(),
            created_at: now,
            health: None,
            detail: None,
        })
        .collect()
}

/// Whether a live claim's holder is warned now: less than `warn_before` is left, and the
/// lease hasn't run out (the reaper expires those). Renewals extend `lease_until`, so a lease
/// renewed on time never gets here.
pub fn lease_warning_due(claim: &Claim, warn_before: SignedDuration, now: Timestamp) -> bool {
    now < claim.lease_until && claim.lease_until.duration_since(now) < warn_before
}

/// The `lease_expiring` notice to a claim's holder.
pub fn lease_expiring(task: &TaskId, claim: &Claim, now: Timestamp) -> NewNotice {
    NewNotice {
        agent: claim.agent.clone(),
        kind: NoticeKind::LeaseExpiring,
        task: Some(task.clone()),
        event: None,
        source: lease_source(claim.lease_until),
        created_at: now,
        health: None,
        detail: None,
    }
}

/// A duration as `4m` from a minute up, whole minutes rounded down, and `45s` below.
fn short(d: SignedDuration) -> String {
    let secs = d.as_secs().max(0);
    if secs >= 60 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

const fn level(l: HealthLevel) -> &'static str {
    match l {
        HealthLevel::Ok => "ok",
        HealthLevel::Warn => "warn",
        HealthLevel::Fail => "fail",
    }
}

/// The one line that says what a notice tells, as the inbox shows it after its number and
/// kind (docs/notices.md): `uwb-17: the lease ends in 4m`, and for `health`
/// `health notifier_lag: warn (was ok): p95 22 s (120 notices)`. A run's or a decision's kind
/// says its [`detail`](Notice::detail).
pub fn summary(notice: &Notice) -> String {
    if let Some(h) = &notice.health {
        return format!(
            "health {}: {} (was {}): {}",
            h.check,
            level(h.level),
            level(h.was),
            h.detail
        );
    }
    if let (Some(task), Some(detail)) = (&notice.task, &notice.detail) {
        // The plan is the project's, whatever its root is called:
        // `app roadmap: app-41 moved from Phase 2 to Later (radio not chosen yet)`.
        if notice.kind == NoticeKind::Plan {
            return format!("{} roadmap: {}", task.project, detail.as_str());
        }
        // A run's line starts with its procedure: `uwb-17 pr: ci → audit (head 3f2a1c9)`.
        let colon = if notice.kind == NoticeKind::Step {
            ""
        } else {
            ":"
        };
        return format!("{task}{colon} {}", detail.as_str());
    }
    let what = match notice.kind {
        NoticeKind::LeaseExpiring => match notice.source.parse::<Timestamp>() {
            Ok(until) => format!(
                "the lease ends in {}",
                short(until.duration_since(notice.created_at))
            ),
            Err(_) => "the lease ends soon".to_owned(),
        },
        NoticeKind::TakenBack => "the claim was taken back".to_owned(),
        NoticeKind::Expired => "the claim expired".to_owned(),
        NoticeKind::NoteAdded => "another agent added a note".to_owned(),
        NoticeKind::Ready => "ready".to_owned(),
        NoticeKind::Blocked => "blocked".to_owned(),
        NoticeKind::Closed => "closed".to_owned(),
        NoticeKind::Claimed => "claimed".to_owned(),
        NoticeKind::Step => "the procedure advanced".to_owned(),
        NoticeKind::Decision => "a decision is waiting".to_owned(),
        NoticeKind::Answered => "the decision was answered".to_owned(),
        NoticeKind::SentBack => "the run was sent back".to_owned(),
        NoticeKind::Plan => "the plan changed".to_owned(),
        NoticeKind::Comment => "a comment on the pull request".to_owned(),
        NoticeKind::Health => "health".to_owned(),
    };
    match &notice.task {
        Some(task) => format!("{task}: {what}"),
        None => what,
    }
}

/// The notifier's batching of pushes (docs/notices.md, "How a push goes"): what was written
/// into the inboxes waits per recipient until the window, counted from the first item, has
/// passed, so closing an epic's last subtask is one push, not ten.
#[derive(Debug, Clone)]
pub struct PushBatch<T> {
    window: SignedDuration,
    opened: Option<Timestamp>,
    items: BTreeMap<AgentId, Vec<T>>,
}

impl<T> PushBatch<T> {
    /// An empty batch with this window.
    pub const fn new(window: SignedDuration) -> Self {
        Self {
            window,
            opened: None,
            items: BTreeMap::new(),
        }
    }

    /// Adds an item for `recipient`; the first item opens the window at `now`.
    pub fn add(&mut self, recipient: AgentId, item: T, now: Timestamp) {
        self.opened.get_or_insert(now);
        self.items.entry(recipient).or_default().push(item);
    }

    /// Whether nothing waits.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Whether the window has passed at `now`: from the first item, at least its length.
    pub fn due(&self, now: Timestamp) -> bool {
        self.opened
            .is_some_and(|opened| now.duration_since(opened) >= self.window)
    }

    /// How long from `now` until the window passes, zero if it has; none if nothing waits.
    pub fn wait(&self, now: Timestamp) -> Option<SignedDuration> {
        let opened = self.opened?;
        let left = self.window.checked_sub(now.duration_since(opened))?;
        Some(left.max(SignedDuration::ZERO))
    }

    /// Everything waiting, per recipient in the order added, leaving the batch empty.
    #[must_use]
    pub fn take(&mut self) -> BTreeMap<AgentId, Vec<T>> {
        self.opened = None;
        core::mem::take(&mut self.items)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::event::{EventTask, HistoryPosition};
    use crate::ids::{ClaimEpoch, ClaimToken};
    use crate::notice::{HealthChange, NoticeNumber};

    fn agent(s: &str) -> AgentId {
        s.parse().unwrap()
    }

    fn now() -> Timestamp {
        "2026-12-10T12:00:00Z".parse().unwrap()
    }

    fn sub(who: &str, project: Option<&str>, kinds: &[NoticeKind]) -> Subscription {
        Subscription {
            agent: agent(who),
            project: project.map(|p| p.parse().unwrap()),
            notices: kinds.iter().copied().collect(),
            expires_at: None,
        }
    }

    fn entry(verb: EventVerb, actor: &str, before: Option<serde_json::Value>) -> HistoryEntry {
        HistoryEntry {
            id: EventId::new("ev1").unwrap(),
            task: Some(EventTask {
                id: "uwb-17".parse().unwrap(),
                position: HistoryPosition {
                    task_rev: Revision::FIRST,
                    seq: 0,
                },
            }),
            actor: Actor::Agent(agent(actor)),
            verb,
            before,
            after: None,
            at: now(),
        }
    }

    fn told(notices: &[NewNotice]) -> Vec<(String, NoticeKind)> {
        notices
            .iter()
            .map(|n| (n.agent.to_string(), n.kind))
            .collect()
    }

    fn claim_of(who: &str) -> serde_json::Value {
        json!({"status": "in_progress", "claim": {"agent": who, "epoch": 1, "lease_until": "2026-12-10T12:15:00Z"}})
    }

    #[test]
    fn subscribers_match_their_project_or_every_project_live_and_once() {
        let subs = [
            sub("mac:a", Some("uwb"), &[NoticeKind::Ready]),
            sub("mac:a", None, &[NoticeKind::Ready]),
            sub("mac:b", Some("web"), &[NoticeKind::Ready]),
            sub("mac:c", None, &[NoticeKind::Closed]),
            Subscription {
                expires_at: Some(now()),
                ..sub("mac:d", None, &[NoticeKind::Ready])
            },
            sub("mac:e", Some("web"), &[NoticeKind::Health]),
            Subscription {
                expires_at: Some(now() + SignedDuration::from_secs(1)),
                ..sub("mac:f", None, &[NoticeKind::Ready])
            },
        ];
        let uwb: ProjectKey = "uwb".parse().unwrap();
        let ready = subscribers(&subs, Some(&uwb), NoticeKind::Ready, now());
        assert_eq!(
            ready,
            BTreeSet::from([agent("mac:a"), agent("mac:f")]),
            "a subscription lapses at its instant"
        );
        // Health belongs to no project: a project's subscription that names it hears it.
        let health = subscribers(&subs, None, NoticeKind::Health, now());
        assert_eq!(health, BTreeSet::from([agent("mac:e")]));
    }

    #[test]
    fn a_release_by_another_agent_is_taken_back_and_by_the_holder_is_nothing() {
        let subs = [];
        for verb in [EventVerb::Released, EventVerb::Closed, EventVerb::Blocked] {
            let by_orch = entry(verb, "mac:orch", Some(claim_of("mac:w1")));
            let facts = EventFacts {
                entry: &by_orch,
                holder: None,
                ready: false,
            };
            assert_eq!(
                told(&event_notices(&facts, &subs, now())),
                [("mac:w1".to_owned(), NoticeKind::TakenBack)],
                "{verb:?}"
            );
            let by_self = entry(verb, "mac:w1", Some(claim_of("mac:w1")));
            let facts = EventFacts {
                entry: &by_self,
                ..facts
            };
            assert!(event_notices(&facts, &subs, now()).is_empty(), "{verb:?}");
        }
    }

    #[test]
    fn an_expiry_tells_the_holder_and_subscribers_once_each() {
        let subs = [
            sub("mac:w1", None, &NoticeKind::DEFAULT),
            sub("mac:orch", Some("uwb"), &NoticeKind::DEFAULT),
            sub("mac:other", Some("web"), &NoticeKind::DEFAULT),
        ];
        let e = entry(EventVerb::Expired, "mac:w2", Some(claim_of("mac:w1")));
        let facts = EventFacts {
            entry: &e,
            holder: None,
            ready: false,
        };
        let notices = event_notices(&facts, &subs, now());
        assert_eq!(
            told(&notices),
            [
                ("mac:orch".to_owned(), NoticeKind::Expired),
                ("mac:w1".to_owned(), NoticeKind::Expired),
            ]
        );
        assert!(
            notices
                .iter()
                .all(|n| n.source == "ev1" && n.event.is_some())
        );
        // The holder is told with no subscription at all.
        assert_eq!(
            told(&event_notices(&facts, &[], now())),
            [("mac:w1".to_owned(), NoticeKind::Expired)]
        );
    }

    #[test]
    fn a_note_tells_the_holder_unless_it_wrote_it() {
        let e = entry(EventVerb::NoteAdded, "mac:orch", None);
        let holder = agent("mac:w1");
        let facts = EventFacts {
            entry: &e,
            holder: Some(&holder),
            ready: false,
        };
        assert_eq!(
            told(&event_notices(&facts, &[], now())),
            [("mac:w1".to_owned(), NoticeKind::NoteAdded)]
        );
        let own = entry(EventVerb::NoteAdded, "mac:w1", None);
        let facts = EventFacts {
            entry: &own,
            ..facts
        };
        assert!(
            event_notices(&facts, &[], now()).is_empty(),
            "expected nothing"
        );
        // Its report, which the run's end that another agent made keeps as a note.
        for (author, notices) in [("mac:w1", 0), ("mac:w2", 1)] {
            let kept = HistoryEntry {
                after: Some(json!({"kind": "report", "author": author})),
                ..e.clone()
            };
            let facts = EventFacts {
                entry: &kept,
                ..facts
            };
            let told = event_notices(&facts, &[], now());
            assert_eq!(told.len(), notices, "{author}");
        }
    }

    /// A person's comment reaches the holder as `note_added` and the subscribers as `comment`;
    /// one from outside is no `note_added`, and a holder that names `comment` is told of it as
    /// any subscriber is. The lines are compared whole.
    #[test]
    fn a_comment_is_told_by_its_kind_in_fixed_words() {
        let holder = agent("mac:w1");
        let subs = [
            sub("mac:orch", Some("uwb"), &[NoticeKind::Comment]),
            sub("mac:w1", None, &[NoticeKind::Comment]),
            sub("mac:other", None, &[NoticeKind::Step, NoticeKind::Closed]),
            sub("mac:web", Some("web"), &[NoticeKind::Comment]),
        ];
        let lines = |kind: &str, actor: &str| -> Vec<(String, NoticeKind, String)> {
            let entry = HistoryEntry {
                after: Some(json!({"kind": kind, "author": actor})),
                ..entry(EventVerb::NoteAdded, actor, None)
            };
            let facts = EventFacts {
                entry: &entry,
                holder: Some(&holder),
                ready: false,
            };
            event_notices(&facts, &subs, now())
                .into_iter()
                .map(|n| {
                    assert_eq!(n.check(), Ok(()));
                    let n = n.numbered(NoticeNumber::FIRST);
                    (n.agent.to_string(), n.kind, summary(&n))
                })
                .collect()
        };
        let line = |who: &str, kind: NoticeKind, text: &str| {
            (who.to_owned(), kind, format!("uwb-17: {text}"))
        };
        let person = line(
            "mac:orch",
            NoticeKind::Comment,
            "a person commented on the pull request",
        );
        assert_eq!(
            lines("comment", "pc:ci-reporter"),
            [
                person.clone(),
                line(
                    "mac:w1",
                    NoticeKind::NoteAdded,
                    "another agent added a note"
                ),
            ]
        );
        // The holder's own note tells it nothing, by either name.
        assert_eq!(lines("comment", "mac:w1"), [person]);
        let outside = "somebody from outside commented, for a person to read";
        assert_eq!(
            lines("outside", "pc:ci-reporter"),
            [
                line("mac:orch", NoticeKind::Comment, outside),
                line("mac:w1", NoticeKind::Comment, outside),
            ]
        );
        // Any other note, one of a kind that this build doesn't know included, is as before.
        for kind in ["progress", "finding", "question", "report", "plan"] {
            assert_eq!(
                lines(kind, "mac:orch"),
                [line(
                    "mac:w1",
                    NoticeKind::NoteAdded,
                    "another agent added a note"
                )],
                "{kind}"
            );
        }
    }

    #[test]
    fn subscriber_kinds_follow_the_verb_and_ready_follows_readiness() {
        let subs = [sub(
            "mac:orch",
            None,
            &[
                NoticeKind::Ready,
                NoticeKind::Blocked,
                NoticeKind::Closed,
                NoticeKind::Claimed,
            ],
        )];
        let case = |verb, ready| {
            let e = entry(verb, "mac:x", None);
            let facts = EventFacts {
                entry: &e,
                holder: None,
                ready,
            };
            told(&event_notices(&facts, &subs, now()))
                .into_iter()
                .map(|(_, k)| k)
                .collect::<Vec<_>>()
        };
        assert_eq!(case(EventVerb::Claimed, false), [NoticeKind::Claimed]);
        assert_eq!(case(EventVerb::Blocked, false), [NoticeKind::Blocked]);
        assert_eq!(case(EventVerb::Closed, false), [NoticeKind::Closed]);
        for verb in [
            EventVerb::Created,
            EventVerb::Unblocked,
            EventVerb::Reopened,
        ] {
            assert_eq!(case(verb, true), [NoticeKind::Ready], "{verb:?}");
            assert!(case(verb, false).is_empty(), "{verb:?}");
        }
        for verb in [EventVerb::Revived, EventVerb::Edited, EventVerb::Deferred] {
            assert!(case(verb, true).is_empty(), "{verb:?}");
        }
    }

    fn claim(lease_until: Timestamp) -> Claim {
        Claim {
            agent: agent("mac:w1"),
            token: ClaimToken::from_hex("ab".repeat(32)).unwrap(),
            epoch: ClaimEpoch::NEVER.next().unwrap(),
            claimed_at: now(),
            lease_until,
            lease: None,
        }
    }

    #[test]
    fn a_lease_warns_inside_warn_before_and_not_once_it_ran_out() {
        let warn = SignedDuration::from_mins(5);
        let at = |secs| now() + SignedDuration::from_secs(secs);
        assert!(
            !lease_warning_due(&claim(at(300)), warn, now()),
            "exactly 5m left"
        );
        assert!(lease_warning_due(&claim(at(299)), warn, now()));
        assert!(lease_warning_due(&claim(at(1)), warn, now()));
        assert!(!lease_warning_due(&claim(now()), warn, now()), "expired");
        let n = lease_expiring(&"uwb-17".parse().unwrap(), &claim(at(240)), now());
        assert_eq!(n.source, "2026-12-10T12:04:00Z");
        assert_eq!(
            summary(&n.numbered(NoticeNumber::new(1843))),
            "uwb-17: the lease ends in 4m"
        );
    }

    /// A `ready` with no event of its own goes to each subscriber that names `ready` for the
    /// task's project or for every one, with the source it was given.
    #[test]
    fn a_ready_notice_goes_to_each_subscriber_of_the_project() {
        let subs = [
            sub("mac:all", None, &[NoticeKind::Ready]),
            sub("mac:here", Some("uwb"), &[NoticeKind::Ready]),
            sub("mac:there", Some("web"), &[NoticeKind::Ready]),
            sub("mac:other", None, &[NoticeKind::Closed]),
        ];
        let task: TaskId = "uwb-17".parse().unwrap();
        let notices = ready_notices(&task, None, "defer:t", &subs, now());
        assert_eq!(
            told(&notices),
            [
                ("mac:all".to_owned(), NoticeKind::Ready),
                ("mac:here".to_owned(), NoticeKind::Ready),
            ]
        );
        for n in &notices {
            assert_eq!(n.task.as_ref(), Some(&task));
            assert_eq!((n.event.as_ref(), n.source.as_str()), (None, "defer:t"));
            assert_eq!(n.created_at, now());
        }
        let event: EventId = "ev1".parse().unwrap();
        let notices = ready_notices(&task, Some(&event), "ev1", &subs[..1], now());
        assert_eq!(notices[0].event.as_ref(), Some(&event));
    }

    #[test]
    fn a_health_summary_starts_with_health() {
        let n = NewNotice {
            agent: agent("mac:op"),
            kind: NoticeKind::Health,
            task: None,
            event: None,
            source: "notifier_lag@t".into(),
            created_at: now(),
            health: Some(HealthChange {
                check: "notifier_lag".into(),
                level: HealthLevel::Warn,
                was: HealthLevel::Ok,
                detail: "p95 22 s (120 notices)".into(),
            }),
            detail: None,
        };
        assert_eq!(
            summary(&n.numbered(NoticeNumber::new(1902))),
            "health notifier_lag: warn (was ok): p95 22 s (120 notices)"
        );
    }

    /// A comment's notice names the task and says one of its fixed texts.
    #[test]
    fn a_comments_summary_is_its_task_and_its_detail() {
        let mut n = NewNotice {
            agent: agent("mac:orch"),
            kind: NoticeKind::Comment,
            task: Some("uwb-17".parse().unwrap()),
            event: None,
            source: "ev1".into(),
            created_at: now(),
            health: None,
            detail: Some(NoticeDetail::new("a person commented on the pull request")),
        };
        assert_eq!(n.check(), Ok(()));
        let line = |n: &NewNotice| summary(&n.clone().numbered(NoticeNumber::FIRST));
        assert_eq!(line(&n), "uwb-17: a person commented on the pull request");
        n.detail = None;
        assert_eq!(line(&n), "uwb-17: a comment on the pull request");
    }

    #[test]
    fn a_batch_says_how_long_until_its_window_ends() {
        let mut batch = PushBatch::new(SignedDuration::from_secs(5));
        assert_eq!(batch.wait(now()), None, "nothing waits");
        assert!(batch.is_empty());
        batch.add(agent("mac:a"), 1, now());
        assert!(!batch.is_empty());
        batch.add(agent("mac:b"), 2, now() + SignedDuration::from_secs(3));
        assert_eq!(batch.wait(now()), Some(SignedDuration::from_secs(5)));
        let later = now() + SignedDuration::from_millis(3_500);
        assert_eq!(batch.wait(later), Some(SignedDuration::from_millis(1_500)));
        assert!(!batch.due(later));
        let past = now() + SignedDuration::from_secs(9);
        assert_eq!(batch.wait(past), Some(SignedDuration::ZERO));
        assert!(batch.due(past));
    }

    #[test]
    fn a_batch_is_due_a_window_after_its_first_item_and_empties() {
        let mut batch = PushBatch::new(SignedDuration::from_secs(5));
        assert!(!batch.due(now()), "an empty batch is never due");
        batch.add(agent("mac:a"), 1, now());
        batch.add(agent("mac:b"), 2, now() + SignedDuration::from_secs(3));
        batch.add(agent("mac:a"), 3, now() + SignedDuration::from_secs(4));
        assert!(!batch.due(now() + SignedDuration::from_millis(4_999)));
        assert!(batch.due(now() + SignedDuration::from_secs(5)));
        let taken = batch.take();
        assert_eq!(taken[&agent("mac:a")], [1, 3]);
        assert_eq!(taken[&agent("mac:b")], [2]);
        assert!(batch.is_empty(), "expected nothing");
        assert!(!batch.due(now() + SignedDuration::from_secs(60)));
    }

    #[test]
    fn snapshots_name_the_holder_and_what_a_block_waits_on() {
        let after = json!({"status": "blocked", "blocked": {"reason": "r", "on": "person", "since": "2026-12-10T12:00:00Z"}});
        assert_eq!(snapshot_blocked_on(Some(&after)), Some(BlockedOn::Person));
        assert_eq!(snapshot_blocked_on(Some(&json!({"status": "open"}))), None);
        assert_eq!(
            snapshot_holder(Some(&claim_of("mac:w1"))),
            Some(agent("mac:w1"))
        );
        assert_eq!(snapshot_holder(None), None);
    }

    /// A source is a notice's identity in its inbox, so two deferrals or two revisions of one
    /// task must not share one.
    #[test]
    fn a_ready_from_a_scan_names_the_deferrals_end_or_the_revision() {
        assert_eq!(deferral_source(now()), "defer:2026-12-10T12:00:00Z");
        assert_eq!(revision_source(Revision::FIRST), "rev:1");
    }
}
