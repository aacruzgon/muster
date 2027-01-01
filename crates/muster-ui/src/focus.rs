//! What the detail screens read beyond the poll (wireframes 05 and 06): a task opened in
//! full, with every note and event (`GET /v1/tasks/{id}?notes=true&events=true`, each
//! page followed, #447), and for an agent its claims and its **record**, the recent tasks
//! held by agents of its kind, model and role, from which its track record and its
//! tolerance are worked out.
//!
//! Nothing here is read unless a detail screen is open, and a task whose revision hasn't
//! moved since it was last read is not read again, so a closed task costs one read.
//! GET requests only, through the CLI's client.

use std::collections::BTreeMap;

use jiff::{SignedDuration, Timestamp};
use muster::client::Client;
use muster_api::{AgentView, Growing, LinkView, NoteView, TaskDetail, TaskView};
use muster_core::{AgentId, LinkKind, NoteKind, Revision, TaskId, withheld_text, written_out};
use serde::{Deserialize, Serialize};

use crate::snapshot::{Answer, Dossiers, Snapshot};

/// What a detail screen shows: a task, an agent, or all that needs you.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Focus {
    /// A task (05).
    Task(TaskId),
    /// An agent (06).
    Agent(AgentId),
    /// Everything that needs you, which the overview may have no room for. The poll has it all.
    NeedsYou,
    /// What people from outside wrote on a task's pull request. Its text is in no snapshot: the
    /// live view reads it as you, when you ask, and keeps it only while this is open.
    Outside(TaskId),
}

/// Whether `n` is what somebody from outside wrote, which `musterd` withholds.
pub fn is_outside(n: &NoteView) -> bool {
    n.kind.known() == Some(&NoteKind::Outside)
}

/// What a screen says of a note from outside: its length and where it was written, never its
/// text, whatever the server sent. None for any other note.
pub fn outside_line(n: &NoteView) -> Option<String> {
    if !is_outside(n) {
        return None;
    }
    let mut line = if n.withheld {
        written_out(&n.body)
    } else {
        withheld_text(n.body.chars().count() as u64)
    };
    if let Some(source) = &n.source {
        line.push(' ');
        line.push_str(&written_out(source.as_str()));
    }
    Some(line)
}

impl Focus {
    /// Its address (DESIGN.md, section 3): `@mus-74`, `@agent/mac:r4-notifier`.
    pub fn address(&self) -> String {
        match self {
            Self::Task(id) => format!("@{id}"),
            Self::Agent(id) => format!("@agent/{id}"),
            Self::NeedsYou => "@needs-you".to_owned(),
            Self::Outside(id) => format!("@{id}/outside"),
        }
    }
}

/// What an agent does on a task, from what the task records: the API has no role field,
/// so a task labelled `audit` (or titled `Audit PR #N: …`, as the audit procedure names
/// them) is an audit, and the rest are work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Role {
    /// Implementation work.
    Worker,
    /// An audit of another agent's pull request.
    Auditor,
}

impl Role {
    /// Its name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Auditor => "auditor",
        }
    }
}

/// The role `task` gives its holder.
pub fn role(task: &TaskView) -> Role {
    if task.labels.contains("audit") || audited_pr(task).is_some() {
        Role::Auditor
    } else {
        Role::Worker
    }
}

/// The pull request an audit task audits: `N` of a title `Audit PR #N: …`.
pub fn audited_pr(task: &TaskView) -> Option<u64> {
    let rest = task.title.as_str().strip_prefix("Audit PR #")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// The audits of task `id`, oldest first: the audit tasks (by [`role`]) linked to it with
/// `relates_to`, either way round, as the audit procedure links every audit task to the
/// task it audits (docs/development/audit.md). A re-audit is a new audit task, so the last
/// is the newest. Pull request numbers in titles aren't matched: a task's notes name other
/// tasks' pull requests, and one task's work can span several.
pub fn linked_audits<'a>(
    tasks: &'a [TaskView],
    id: &TaskId,
    links: &[LinkView],
) -> Vec<&'a TaskView> {
    let mut out: Vec<&TaskView> = links
        .iter()
        .filter(|l| l.kind.known() == Some(&LinkKind::RelatesTo))
        .filter_map(|l| {
            if l.from == *id {
                Some(&l.to)
            } else if l.to == *id {
                Some(&l.from)
            } else {
                None
            }
        })
        .filter_map(|other| tasks.iter().find(|t| t.id == *other))
        .filter(|t| t.id != *id && role(t) == Role::Auditor)
        .collect();
    out.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    out.dedup_by(|a, b| a.id == b.id);
    out
}

/// When audit tasks began: the creation of the first audit task in the list
/// ([`before_audit_tasks`]).
pub fn audits_began(tasks: &[TaskView]) -> Option<Timestamp> {
    tasks
        .iter()
        .filter(|t| role(t) == Role::Auditor)
        .map(|t| t.created_at)
        .min()
}

/// Whether work went up before audit tasks began (`began`), so that its audit, if it had
/// one, was no Muster task: no audit recorded, and not a missed one. Work goes up when a
/// holder first names its pull request (`named`, [`worker_pr`]), else when it closed: a
/// pull request audited just before the first audit task can close just after it. With no
/// audit task at all, all work is from before.
pub fn before_audit_tasks(
    named: Option<Timestamp>,
    closed: Timestamp,
    began: Option<Timestamp>,
) -> bool {
    began.is_none_or(|b| named.unwrap_or(closed) < b)
}

/// Task `id`'s links as read: its full read's, else the poll's; none when neither read it.
pub fn links_of<'a>(snapshot: &'a Snapshot, id: &TaskId) -> Option<&'a [LinkView]> {
    snapshot
        .dossiers
        .as_ref()
        .and_then(|d| d.task(id))
        .or_else(|| snapshot.details.iter().find(|d| d.task.id == *id))
        .map(|d| d.links.as_slice())
}

/// The pull request a task's holders say is theirs, and when one of them first named it:
/// of the pull requests named in its holders' progress and report notes, the one named
/// most, the first named on a tie (a worker names its own before one it builds on); else
/// the one its report names most. A finding, or another agent's note, often names another
/// task's pull request, so neither counts.
pub fn worker_pr(
    report: Option<&str>,
    notes: &[NoteView],
    holders: &[AgentId],
) -> Option<(u64, Option<Timestamp>)> {
    let theirs = |n: &&NoteView| {
        holders.contains(&n.author)
            && matches!(n.kind.known(), Some(NoteKind::Progress | NoteKind::Report))
    };
    let mut named: Vec<u64> = notes
        .iter()
        .filter(theirs)
        .flat_map(|n| crate::model::prs_named(&n.body))
        .collect();
    if named.is_empty() {
        named = report.map(crate::model::prs_named).unwrap_or_default();
    }
    // Each number with how often it is named, in the order first named.
    let mut tally: Vec<(u64, usize)> = Vec::new();
    for n in named {
        match tally.iter_mut().find(|(m, _)| *m == n) {
            Some(t) => t.1 += 1,
            None => tally.push((n, 1)),
        }
    }
    // `min_by_key` keeps the first of equals: on a tie, the first named.
    let (pr, _) = tally
        .into_iter()
        .min_by_key(|(_, times)| std::cmp::Reverse(*times))?;
    let first = notes
        .iter()
        .filter(theirs)
        .find(|n| crate::model::prs_named(&n.body).contains(&pr))
        .map(|n| n.created_at);
    Some((pr, first))
}

/// Who holds `task`, or held it last.
pub fn holder(task: &TaskView) -> Option<&AgentId> {
    task.claim
        .as_ref()
        .map(|c| &c.agent)
        .or_else(|| task.last_claim.as_ref().map(|c| &c.agent))
}

/// An agent's kind and model, as it reported them (`claude · opus 5.5`): the unit a track
/// record is kept for.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Make {
    /// Its kind, as recorded.
    pub kind: String,
    /// Its model, as it reported it.
    pub model: Option<String>,
}

impl Make {
    /// The make of `agent` as the agents list shows it.
    pub fn of(agent: &AgentView) -> Self {
        Self {
            kind: match &agent.kind {
                Growing::Known(k) => k.to_string(),
                Growing::Unknown(name) => name.clone(),
            },
            model: agent.model.clone(),
        }
    }

    /// `claude · opus 5.5`, or the kind alone.
    pub fn words(&self) -> String {
        match &self.model {
            Some(m) => format!("{} · {m}", self.kind),
            None => self.kind.clone(),
        }
    }
}

/// The agents list's entry for `agent`, when the list was read and holds it.
pub fn agent_view<'a>(snapshot: &'a Snapshot, agent: &AgentId) -> Option<&'a AgentView> {
    match &snapshot.agents {
        Some(Answer::Answered(list)) => list.agents.iter().find(|a| a.agent == *agent),
        _ => None,
    }
}

/// The most tasks an agent's record reads: one request each the first time, none after
/// for a task that doesn't change.
pub const RECORD_TASKS: usize = 40;

/// How far back an agent's record looks, by each task's last change.
pub const RECORD_WITHIN: SignedDuration = SignedDuration::from_hours(24 * 30);

/// The tasks `agent` holds now, in id order.
pub fn claims<'a>(snapshot: &'a Snapshot, agent: &AgentId) -> Vec<&'a TaskView> {
    snapshot
        .tasks
        .iter()
        .filter(|t| t.claim.as_ref().is_some_and(|c| c.agent == *agent))
        .collect()
}

/// The role `agent` plays now: its claim's, else its last task's, else work.
pub fn role_of(snapshot: &Snapshot, agent: &AgentId) -> Role {
    claims(snapshot, agent).first().map_or_else(
        || {
            snapshot
                .tasks
                .iter()
                .filter(|t| holder(t) == Some(agent))
                .max_by_key(|t| t.updated_at)
                .map_or(Role::Worker, role)
        },
        |t| role(t),
    )
}

/// The record of `agent` as of `now`: the tasks held, now or last, by agents of its make
/// in its role, changed within [`RECORD_WITHIN`], the most recently changed first, at
/// most [`RECORD_TASKS`]. Without the agents list (or with the agent not in it), only its
/// own tasks. A task held by such an agent and then by another is not counted: only the
/// holder a task records is known.
pub fn record<'a>(snapshot: &'a Snapshot, agent: &AgentId, now: Timestamp) -> Vec<&'a TaskView> {
    let make = agent_view(snapshot, agent).map(Make::of);
    let wanted = role_of(snapshot, agent);
    let since = now.checked_sub(RECORD_WITHIN).unwrap_or(Timestamp::MIN);
    let same = |held: &AgentId| {
        held == agent
            || make
                .as_ref()
                .is_some_and(|m| agent_view(snapshot, held).is_some_and(|v| Make::of(v) == *m))
    };
    let mut out: Vec<&TaskView> = snapshot
        .tasks
        .iter()
        .filter(|t| t.updated_at >= since && role(t) == wanted)
        .filter(|t| holder(t).is_some_and(same))
        .collect();
    out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.id.cmp(&b.id)));
    out.truncate(RECORD_TASKS);
    out
}

/// The tasks to read in full for `focus`, each at its revision now: the task itself and
/// its audits, or the agent's claims and its record.
pub fn wanted(snapshot: &Snapshot, focus: &Focus, now: Timestamp) -> Vec<(TaskId, Revision)> {
    let mut out: Vec<(TaskId, Revision)> = Vec::new();
    let mut push = |t: &TaskView| {
        if !out.iter().any(|(id, _)| *id == t.id) {
            out.push((t.id.clone(), t.rev));
        }
    };
    match focus {
        Focus::Task(id) => {
            if let Some(t) = snapshot.tasks.iter().find(|t| t.id == *id) {
                push(t);
            }
            // Its audits, for when each closed: known once its links are read.
            let links = links_of(snapshot, id).unwrap_or_default();
            for a in linked_audits(&snapshot.tasks, id, links) {
                push(a);
            }
        }
        Focus::Agent(agent) => {
            for t in claims(snapshot, agent) {
                push(t);
            }
            for t in record(snapshot, agent, now) {
                push(t);
            }
        }
        Focus::NeedsYou | Focus::Outside(_) => {}
    }
    out
}

/// Reads each task of `wanted` in full, keeping from `kept` (the last read for the same
/// focus) each task at the same revision. A failed read stops the reading (a busy server
/// gets no more requests this round): its words are kept, with what was read before it
/// and what `kept` holds for the rest, each with up to when it was current
/// ([`Dossiers::as_of`]).
pub fn read(
    client: &Client,
    focus: &Focus,
    wanted: &[(TaskId, Revision)],
    kept: Option<&Dossiers>,
    now: Timestamp,
) -> Dossiers {
    let kept = kept.filter(|k| k.focus == *focus);
    let mut details = Vec::with_capacity(wanted.len());
    let mut failure = None;
    let mut as_of = BTreeMap::new();
    let mut keep = |id: &TaskId, old: Option<&TaskDetail>, details: &mut Vec<TaskDetail>| {
        if let (Some(old), Some(kept)) = (old, kept) {
            // Still behind from an earlier failure, or current until this read.
            as_of.insert(id.clone(), kept.as_of.get(id).copied().unwrap_or(kept.at));
            details.push(old.clone());
        }
    };
    for (id, rev) in wanted {
        let old = kept.and_then(|k| k.task(id));
        if let Some(old) = old.filter(|d| d.task.rev == *rev) {
            details.push(old.clone());
            continue;
        }
        if failure.is_some() {
            keep(id, old, &mut details);
            continue;
        }
        match client.task_detail(id, true, true) {
            Ok(d) => details.push(d),
            Err(e) => {
                failure = Some(format!("{id}: {e}"));
                keep(id, old, &mut details);
            }
        }
    }
    Dossiers {
        focus: focus.clone(),
        at: now,
        details,
        failure,
        as_of,
    }
}

#[cfg(test)]
mod tests {
    use super::{Focus, Role, audited_pr, role};

    fn task(title: &str, labels: &[&str]) -> muster_api::TaskView {
        let mut t: muster_api::TaskView = serde_json::from_value(serde_json::json!({
            "schema": "muster.task/1", "id": "mus-1", "title": title, "body": "",
            "kind": "task", "priority": 2, "status": "open", "labels": labels,
            "acceptance": [], "files": [], "claim_epoch": 0, "rev": 1,
            "created_at": "2026-12-08T10:00:00Z", "updated_at": "2026-12-08T10:00:00Z"
        }))
        .expect("a task");
        t.labels = labels.iter().map(|l| (*l).to_owned()).collect();
        t
    }

    #[test]
    fn an_audit_is_known_by_its_label_or_its_title() {
        assert_eq!(
            audited_pr(&task("Audit PR #66: the notices", &[])),
            Some(66)
        );
        assert_eq!(audited_pr(&task("Audit PR #: nothing", &[])), None);
        assert_eq!(audited_pr(&task("audit PR #66", &[])), None);
        assert_eq!(role(&task("Audit PR #66: x", &[])), Role::Auditor);
        assert_eq!(role(&task("re-check", &["audit"])), Role::Auditor);
        assert_eq!(role(&task("K11: notices", &["contract"])), Role::Worker);
    }

    #[test]
    fn addresses_follow_the_design() {
        let task = Focus::Task("mus-74".parse().expect("an id"));
        let agent = Focus::Agent("mac:r4-notifier".parse().expect("an agent"));
        assert_eq!(task.address(), "@mus-74");
        assert_eq!(agent.address(), "@agent/mac:r4-notifier");
    }
}
