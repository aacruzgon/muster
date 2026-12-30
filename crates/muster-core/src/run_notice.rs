//! The notices of a task's procedure run and of its decisions (docs/procedures.md, "Events and
//! notices"), sans I/O: `step`, `decision`, `answered`, `sent_back`, and the `ready` of a run
//! that comes to a `work` step nobody holds.
//!
//! `musterd` gives [`run_notices`] what one run event says ([`RunMove`]), where its commit found
//! the run, and what the task's history says up to then ([`Past`]). Nothing here is about the
//! moment the notifier reads the event, but [`RunFacts::ready`] and who holds a voided task:
//! a notifier that catches up says what happened, not what holds since.

use core::num::NonZeroU32;
use std::collections::BTreeSet;

use jiff::Timestamp;
use serde_json::Value as Json;

use crate::event::{EventVerb, HistoryEntry};
use crate::ids::{AgentId, TaskId};
use crate::notice::{NewNotice, NoticeDetail, NoticeKind};
use crate::notify::{event_source, ready_notices, snapshot_holder, subscribers};
use crate::procedure::{Decision, DecisionAddressee, ProcedureDef, Run, RunEnd, StepKind};
use crate::subscription::Subscription;

/// Whether an import wrote the event (`after.imported`, a key no task field may have). Nothing
/// is sent for one, whatever its verb (docs/procedures.md, "Export, import and restore").
pub fn is_imported(entry: &HistoryEntry) -> bool {
    entry
        .after
        .as_ref()
        .and_then(|after| after.get("imported"))
        .and_then(Json::as_bool)
        == Some(true)
}

/// The run an event is about: the definition it follows, and its head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunLabel {
    /// The procedure's name.
    pub name: String,
    /// The version the run pinned.
    pub version: NonZeroU32,
    /// The run's head, if it has one.
    pub head: Option<String>,
}

impl RunLabel {
    /// The label of a run as a task holds it.
    pub fn of(run: &Run) -> Option<Self> {
        Some(Self {
            name: run.name.clone(),
            version: NonZeroU32::new(run.version)?,
            head: run.head.clone(),
        })
    }
}

/// What a task's history says up to an event, by its entries in order ([`Past::then`]): what
/// that event's own `before` and `after` leave out, since they hold only what changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Past {
    /// Who holds the task.
    pub holder: Option<AgentId>,
    /// The run, if the history says which it follows: an import's doesn't.
    pub run: Option<RunLabel>,
    /// The numbers of the task's open decisions.
    pub open: BTreeSet<u32>,
    /// The last time the run was sent back.
    pub back: Option<Back>,
}

/// A run sent back, and how far it has come since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Back {
    /// Why, as [`RunMove`] says it.
    pub why: NoticeDetail,
    /// The steps the run has left since.
    pub left: BTreeSet<String>,
}

impl Past {
    /// The history with `entry` after it.
    pub fn then(&mut self, entry: &HistoryEntry) {
        let after = entry.after.as_ref();
        match entry.verb {
            EventVerb::Claimed | EventVerb::Revived => self.holder = snapshot_holder(after),
            EventVerb::Expired | EventVerb::Released | EventVerb::Closed | EventVerb::Blocked => {
                self.holder = None;
            }
            EventVerb::ProcedureStarted => {
                self.run = after.and_then(|after| {
                    Some(RunLabel {
                        name: after.get("name")?.as_str()?.to_owned(),
                        version: serde_json::from_value(after.get("version")?.clone()).ok()?,
                        head: None,
                    })
                });
            }
            _ => {}
        }
        if let Some(change) = RunMove::of(entry) {
            self.moved(&change);
        }
        let Some(after) = after else { return };
        if entry.verb.records_run()
            && let (Some(run), Some(head)) = (&mut self.run, after.get("head"))
        {
            run.head = head.as_str().map(str::to_owned);
        }
        if entry.verb.records_decisions()
            && let Some(held) = after.get("decisions").and_then(Json::as_array)
        {
            self.open = held
                .iter()
                .filter(|d| d.get("answered").and_then(Json::as_bool) == Some(false))
                .filter_map(|d| u32::try_from(d.get("n")?.as_u64()?).ok())
                .collect();
        }
    }
}

impl Past {
    fn moved(&mut self, change: &RunMove) {
        if change.ended.is_some() || change.verb == EventVerb::ProcedureStarted {
            self.back = None;
        } else if change.sends_back() && (change.from != change.step || self.back.is_none()) {
            self.back = Some(Back {
                why: NoticeDetail::new(&change.why()),
                left: BTreeSet::new(),
            });
        } else if let Some(back) = &mut self.back
            && change.from != change.step
        {
            back.left.insert(change.from.clone());
        }
    }
}

/// What one run event says of its run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunMove {
    verb: EventVerb,
    /// The step the run was at.
    from: String,
    /// The step it is at.
    step: String,
    /// The round it was in, and the one it is in.
    rounds: (u64, u64),
    ended: Option<RunEnd>,
    /// Whether it entered `step`, again or for the first time.
    entered: bool,
    /// The head, if the event changed it.
    new_head: Option<String>,
    reason: Option<String>,
    /// The spawned task the run awaited and no longer does.
    awaited: Option<TaskId>,
}

impl RunMove {
    /// What `entry` says, if it is a run's event.
    pub fn of(entry: &HistoryEntry) -> Option<Self> {
        if !entry.verb.records_run() {
            return None;
        }
        let after = entry.after.as_ref()?;
        let before = |key: &str| entry.before.as_ref().and_then(|before| before.get(key));
        let text = |value: Option<&Json>| value.and_then(Json::as_str).map(str::to_owned);
        let step = text(after.get("step"))?;
        let round = after.get("round")?.as_u64()?;
        let moved = before("step").is_some() || before("round").is_some();
        let ended = after
            .get("ended")
            .and_then(|ended| serde_json::from_value(ended.clone()).ok());
        Some(Self {
            verb: entry.verb,
            from: text(before("step")).unwrap_or_else(|| step.clone()),
            step,
            rounds: (
                before("round").and_then(Json::as_u64).unwrap_or(round),
                round,
            ),
            ended,
            entered: ended.is_none() && (moved || entry.verb == EventVerb::ProcedureStarted),
            new_head: text(after.get("head")),
            reason: text(after.get("reason")),
            awaited: before("awaits")
                .and_then(Json::as_str)
                .and_then(|id| id.parse().ok()),
        })
    }

    /// The spawned task whose round the event made void under its holder. A pass or a failure
    /// of a `task` step ends its round too, but it is that holder's own verdict, so nobody is
    /// told of it.
    pub fn voided(&self) -> Option<&TaskId> {
        match self.verb {
            EventVerb::StepReset
            | EventVerb::StepBreached
            | EventVerb::ProcedureDetached
            | EventVerb::ProcedureEnded => self.awaited.as_ref(),
            _ => None,
        }
    }

    /// The step the run was at before the event, and none for the event that starts it.
    pub fn origin(&self) -> Option<&str> {
        (self.verb != EventVerb::ProcedureStarted).then_some(self.from.as_str())
    }

    /// Whether the event sent the run back: a failure, a new head or a retry.
    const fn sends_back(&self) -> bool {
        matches!(self.verb, EventVerb::StepFailed | EventVerb::StepReset)
    }

    /// Whether subscribers to `step` are told: the run moved or ended. Its start and a report
    /// that moves nothing aren't among them.
    const fn is_a_step(&self) -> bool {
        !matches!(
            self.verb,
            EventVerb::ProcedureStarted | EventVerb::StepReported
        )
    }

    /// Why the run didn't go on, as its event says.
    fn why(&self) -> String {
        if let Some(reason) = &self.reason {
            return reason.clone();
        }
        match (self.verb, &self.new_head) {
            (EventVerb::StepBreached, _) => "the run was breached".to_owned(),
            (EventVerb::ProcedureEnded, _) => "the run was abandoned".to_owned(),
            (_, Some(head)) => format!("new head {}", short(head)),
            _ if self.from == self.step => "the step was retried".to_owned(),
            _ => "the run was reset".to_owned(),
        }
    }

    /// The `step` notice's line after its task: `pr: ci → audit (head 3f2a1c9)`.
    fn line(&self, run: Option<&RunLabel>) -> String {
        let (from, step) = (&self.from, &self.step);
        let what = match self.verb {
            EventVerb::StepFailed => format!("{from} failed → {step}"),
            EventVerb::StepReset if from == step => format!("{step} restarted"),
            EventVerb::StepReset => format!("{from} reset → {step}"),
            EventVerb::StepBreached => format!("breached at {step}"),
            EventVerb::ProcedureDetached => format!("detached at {step}"),
            EventVerb::ProcedureEnded => format!("abandoned at {step}"),
            _ if self.ended.is_some() => format!("{from} → done"),
            _ => format!("{from} → {step}"),
        };
        let name = run.map_or_else(String::new, |run| format!("{}: ", run.name));
        let head = run
            .and_then(|run| run.head.as_deref())
            .map_or_else(String::new, |head| format!(" (head {})", short(head)));
        let reason = self
            .reason
            .as_ref()
            .map_or_else(String::new, |reason| format!(": {reason}"));
        format!("{name}{what}{head}{reason}")
    }
}

/// A head as its first seven characters.
fn short(head: &str) -> &str {
    head.get(..7).unwrap_or(head)
}

/// What the notifier knows of one run event besides the event itself.
#[derive(Debug, Clone, Copy)]
pub struct RunFacts<'a> {
    /// The event, as the change feed gave it.
    pub entry: &'a HistoryEntry,
    /// What it says.
    pub change: &'a RunMove,
    /// Whether it is the last run event of its commit about the task, so the run stays where
    /// it says: a `decision` step can pass on its own after it.
    pub last: bool,
    /// The step the run was at when the commit began, and none if the commit started the run.
    pub origin: Option<&'a str>,
    /// The run, as of the event.
    pub run: Option<&'a RunLabel>,
    /// The definition it follows.
    pub definition: Option<&'a ProcedureDef>,
    /// The last time the run was sent back, this event included.
    pub back: Option<&'a Back>,
    /// Who held the task when the event's commit moved the run.
    pub holder: Option<&'a AgentId>,
    /// Who holds [`RunMove::voided`].
    pub voided_holder: Option<&'a AgentId>,
    /// The numbers of the decisions that were open then and wait on a person.
    pub asks_person: &'a BTreeSet<u32>,
    /// Whether the task is ready now. Read for a commit's last event, when nobody held the
    /// task and a live subscription would hear a `ready` for its project; `false` when it
    /// wasn't read.
    pub ready: bool,
}

/// The notices one run event makes, created at `now`:
///
/// - `step` to its subscribers, for each move and each end of the run, and to the task's holder
///   too when the run passed a `check` step: whoever built it hears that the checks passed, as
///   `sent_back` says when they failed;
/// - `sent_back` to the task's holder, once the run it was sent back in is at a `work` step
///   again, in the commit that sent it back or in a later one, and to the holder of the spawned
///   task whose round the event made void, naming that task;
/// - `ready` to its subscribers, if the commit brought the run to a `work` step from a step of
///   another kind and nobody held the task;
/// - `decision` to its subscribers, if the run entered a `decision` step with a question open to
///   a person.
pub fn run_notices(
    facts: &RunFacts<'_>,
    subscriptions: &[Subscription],
    now: Timestamp,
) -> Vec<NewNotice> {
    let (entry, change) = (facts.entry, facts.change);
    let Some(task) = entry.task.as_ref().map(|t| &t.id) else {
        return Vec::new();
    };
    let kind_of = |name: &str| {
        let step = facts.definition?.step.iter().find(|s| s.name == name)?;
        Some(step.kind)
    };
    let to = |agent: AgentId, kind, task: &TaskId, detail: &str| NewNotice {
        agent,
        kind,
        task: Some(task.clone()),
        event: Some(entry.id.clone()),
        source: event_source(&entry.id),
        created_at: now,
        health: None,
        detail: Some(NoticeDetail::new(detail)),
    };
    let heard_by = |kind| subscribers(subscriptions, Some(&task.project), kind, now);
    let mut told = Vec::new();
    if change.is_a_step() {
        // A set, so a holder who subscribes too gets one.
        let mut hear = heard_by(NoticeKind::Step);
        if change.verb == EventVerb::StepPassed && kind_of(&change.from) == Some(StepKind::Check) {
            hear.extend(facts.holder.cloned());
        }
        let line = change.line(facts.run);
        told.extend(
            hear.into_iter()
                .map(|agent| to(agent, NoticeKind::Step, task, &line)),
        );
    }
    let is_work = |name: &str| kind_of(name) == Some(StepKind::Work);
    if facts.last && change.entered && is_work(&change.step) {
        if let Some(holder) = facts.holder {
            // Sent back, it may have waited at a `decision` step on the way. A `work` step it
            // left since is where it came back to, and from there it goes on.
            let waited = facts
                .back
                .filter(|back| change.rounds.1 > 1 && !back.left.iter().any(|name| is_work(name)));
            let why = if change.sends_back() {
                Some(change.why())
            } else {
                waited.map(|back| back.why.as_str().to_owned())
            };
            if let Some(why) = why {
                let (step, round) = (&change.step, change.rounds.1);
                let detail = format!("sent back to {step} (round {round}): {why}");
                told.push(to(holder.clone(), NoticeKind::SentBack, task, &detail));
            }
        } else if facts.ready && facts.origin.is_some_and(|origin| !is_work(origin)) {
            let source = event_source(&entry.id);
            told.extend(ready_notices(
                task,
                Some(&entry.id),
                &source,
                subscriptions,
                now,
            ));
        }
    }
    if let (Some(voided), Some(holder)) = (change.voided(), facts.voided_holder) {
        let detail = format!(
            "its round is void ({} round {} of {task}): {}",
            change.from,
            change.rounds.0,
            change.why()
        );
        told.push(to(holder.clone(), NoticeKind::SentBack, voided, &detail));
    }
    // With a decision open the step doesn't pass on its own: the run stays there.
    if change.entered
        && kind_of(&change.step) == Some(StepKind::Decision)
        && !facts.asks_person.is_empty()
    {
        let numbers: Vec<String> = facts.asks_person.iter().map(u32::to_string).collect();
        let (noun, verb) = if numbers.len() == 1 {
            ("decision", "holds")
        } else {
            ("decisions", "hold")
        };
        let detail = format!(
            "{noun} {} {verb} the run at {}",
            numbers.join(", "),
            change.step
        );
        told.extend(
            heard_by(NoticeKind::Decision)
                .into_iter()
                .map(|agent| to(agent, NoticeKind::Decision, task, &detail)),
        );
    }
    told
}

/// The notices of a decision raised or answered, on a task with or without a run: `decision` to
/// the agent it is addressed to, or for `person` to its subscribers, and `answered`, with the
/// answer, to whoever asked. Each goes to its recipient even for its own act. None for another
/// event.
pub fn decision_notices(
    entry: &HistoryEntry,
    subscriptions: &[Subscription],
    now: Timestamp,
) -> Vec<NewNotice> {
    if !entry.verb.records_decisions() {
        return Vec::new();
    }
    let read = || {
        let after = entry.after.as_ref()?;
        let decision: Decision = serde_json::from_value(after.get("decision")?.clone()).ok()?;
        let sent_back = after.get("send_back").and_then(Json::as_bool) == Some(true);
        Some((&entry.task.as_ref()?.id, decision, sent_back))
    };
    let Some((task, decision, sent_back)) = read() else {
        return Vec::new();
    };
    let n = decision.n;
    let (kind, recipients, detail) = if entry.verb == EventVerb::DecisionRaised {
        let recipients = match decision.to {
            DecisionAddressee::Person => subscribers(
                subscriptions,
                Some(&task.project),
                NoticeKind::Decision,
                now,
            ),
            DecisionAddressee::Agent(agent) => BTreeSet::from([agent]),
        };
        let detail = format!("decision {n}: {}", decision.question);
        (NoticeKind::Decision, recipients, detail)
    } else {
        let how = if sent_back {
            "answered, and the run sent back"
        } else {
            "answered"
        };
        let detail = format!(
            "decision {n} {how}: {}",
            decision.answer.unwrap_or_default()
        );
        (NoticeKind::Answered, BTreeSet::from([decision.by]), detail)
    };
    recipients
        .into_iter()
        .map(|agent| NewNotice {
            agent,
            kind,
            task: Some(task.clone()),
            event: Some(entry.id.clone()),
            source: event_source(&entry.id),
            created_at: now,
            health: None,
            detail: Some(NoticeDetail::new(&detail)),
        })
        .collect()
}

#[cfg(test)]
mod tests;
