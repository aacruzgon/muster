//! Wireframe 13's world (`roadmap.json`): five projects, three with a roadmap. Its plans aren't
//! written down: they are worked out here from its tasks, links and a few events with
//! `muster-core`, as `musterd` does, and read through the view's own reader.
//!
//! The file that has this as a module names the crate `ui`.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use jiff::Timestamp;
use muster_api::{RoadmapView, TaskView};
use muster_core::{
    Actor, DecisionAddressee, DisplayStatus, EventTask, EventVerb, HistoryEntry, HistoryPosition,
    Link, LinkKind, PlanEvent, PlanFacts, PlanHistory, PlanRun, PlanTask, PlanTime, PlanView,
    ProjectKey, Revision, TaskId, dated_roadmap,
};
use serde_json::{Value, json};

use super::ui::model::{Display, display};
use super::ui::roadmaps::{self, Asked, Shown};
use super::ui::snapshot::{Answer, Snapshot};

/// The world with no roadmap read yet.
pub(crate) fn unread() -> Snapshot {
    serde_json::from_str(include_str!("../fixtures/roadmap.json")).unwrap()
}

/// The world on the tab's list: a summary of each project's roadmap.
pub(crate) fn listed() -> Snapshot {
    let mut s = unread();
    read(&mut s, &Shown::default());
    s
}

/// The world with `app`'s plan open.
pub(crate) fn opened() -> Snapshot {
    let mut s = unread();
    read(&mut s, &of("app"));
    s
}

/// The plan of `project`, as it is now.
pub(crate) fn of(project: &str) -> Shown {
    Shown {
        project: Some(project.parse().unwrap()),
        ..Shown::default()
    }
}

/// Reads into `s` what the tab wants when it shows `shown`, as its reader would.
pub(crate) fn read(s: &mut Snapshot, shown: &Shown) {
    let wanted = roadmaps::wanted(s, shown);
    let kept = match &s.roadmaps {
        Some(Answer::Answered(kept)) => Some(kept.clone()),
        _ => None,
    };
    let get = |project: &ProjectKey, asked: &Asked, _| Ok(plan(s, project, asked));
    let board = roadmaps::Board::of(s);
    let read = roadmaps::read_with(
        get,
        &board,
        &wanted,
        s.taken_at,
        kept.as_ref(),
        Instant::now,
    );
    s.roadmaps = Some(Answer::Answered(read.unwrap()));
}

/// What `musterd` answers when it is asked for `project`'s roadmap.
pub(crate) fn plan(s: &Snapshot, project: &ProjectKey, asked: &Asked) -> RoadmapView {
    let facts = facts(s, project);
    let history = PlanHistory {
        facts: facts.clone(),
        events: events()
            .into_iter()
            .filter(|e| e.task.project == *project)
            .collect(),
        unread: BTreeSet::new(),
    };
    let whole = |closed| PlanView::Plan {
        under: None,
        closed,
    };
    let (view, time) = match asked {
        Asked::Summary => (PlanView::Summary, PlanTime::Now),
        Asked::Whole { since, closed } => (whole(*closed), PlanTime::Since(*since)),
        Asked::At(at) => (whole(false), PlanTime::At(*at)),
    };
    let found = dated_roadmap(&facts, &history, &view, time, s.taken_at).unwrap();
    RoadmapView::try_from(&found).unwrap()
}

fn facts(s: &Snapshot, project: &ProjectKey) -> PlanFacts {
    let Some(Answer::Answered(graph)) = &s.graph else {
        panic!("the world has its links in the graphs read");
    };
    let links = graph.projects.iter().flat_map(|p| &p.links);
    let links = links.chain(s.details.iter().flat_map(|d| &d.links));
    let links: BTreeSet<(LinkKind, TaskId, TaskId)> = links
        .map(|l| (*l.kind.known().unwrap(), l.from.clone(), l.to.clone()))
        .filter(|(_, from, _)| from.project == *project)
        .collect();
    let parents: BTreeMap<&TaskId, &TaskId> = links
        .iter()
        .filter(|(kind, ..)| *kind == LinkKind::ParentOf)
        .map(|(_, from, to)| (to, from))
        .collect();
    let ready: BTreeSet<&TaskId> = s.ready.iter().collect();
    let of = s.tasks.iter().filter(|t| t.id.project == *project);
    let tasks = of.map(|t| PlanTask {
        parent: parents.get(&t.id).map(|parent| (*parent).clone()),
        ..plan_task(s, t, &ready)
    });
    PlanFacts {
        project: project.clone(),
        root: s
            .projects
            .iter()
            .find(|p| p.key == *project)
            .and_then(|p| p.roadmap.clone()),
        other_roots: BTreeSet::new(),
        tasks: tasks.collect(),
        links: links
            .iter()
            .filter(|(kind, ..)| *kind != LinkKind::ParentOf)
            .map(|(kind, from, to)| Link::new(*kind, from.clone(), to.clone()).unwrap())
            .collect(),
        cut: BTreeSet::new(),
        truncated: false,
    }
}

fn plan_task(s: &Snapshot, t: &TaskView, ready: &BTreeSet<&TaskId>) -> PlanTask {
    let asks = t.decisions.iter().filter(|d| d.answer.is_none());
    let asks = asks.filter(|d| d.to == DecisionAddressee::Person).count();
    PlanTask {
        id: t.id.clone(),
        title: t.title.clone(),
        kind: *t.kind.known().unwrap(),
        priority: t.priority,
        created_at: t.created_at,
        updated_at: t.updated_at,
        parent: None,
        rank: None,
        serves: t.serves.as_ref().map(|serves| serves.task.clone()),
        display: match display(s, t, ready, s.taken_at) {
            Display::Closed => DisplayStatus::Closed,
            Display::Claimed => DisplayStatus::Claimed,
            Display::Ready => DisplayStatus::Ready,
            Display::Waiting => DisplayStatus::Waiting,
            Display::Deferred => DisplayStatus::Deferred,
            Display::Blocked => DisplayStatus::Blocked,
            Display::OnYou => DisplayStatus::OnPerson,
        },
        outcome: t.outcome.as_ref().map(|o| *o.known().unwrap()),
        defer_until: t.defer_until,
        acceptance: t.acceptance.clone(),
        holder: t.claim.as_ref().map(|c| c.agent.clone()),
        blocked_on: t.blocked.as_ref().map(|b| *b.on.known().unwrap()),
        run: t.procedure.as_ref().map(|run| PlanRun {
            step: run.step.clone(),
            round: run.round,
            past_first: run.step != "build",
        }),
        asks_person: u32::try_from(asks).unwrap(),
    }
}

/// What happened to `app`'s plan after your last look, 2026-12-16: three tasks added, two moved,
/// one split into two, one dropped and one done.
fn events() -> Vec<PlanEvent> {
    let placed = |from: Option<&str>, to: &str, why: &str, replaces: &[&str]| {
        let mut after = json!({"parent": to, "rank": null, "reason": why});
        if !replaces.is_empty() {
            after["replaces"] = json!(replaces);
        }
        (
            EventVerb::Placed,
            json!({"parent": from, "rank": null}),
            after,
        )
    };
    let closed = |outcome: &str, report: &str| {
        let after = json!({"status": "closed", "outcome": outcome, "report": report});
        (EventVerb::Closed, json!({"status": "open"}), after)
    };
    let created = || (EventVerb::Created, Value::Null, json!({"status": "open"}));
    let split = "one rewrite is two jobs";
    let all = [
        ("app-38", 18, closed("superseded", split)),
        (
            "app-41",
            18,
            placed(Some("app-21"), "app-21", split, &["app-38"]),
        ),
        (
            "app-44",
            18,
            placed(Some("app-21"), "app-21", split, &["app-38"]),
        ),
        (
            "app-80",
            18,
            placed(Some("app-3"), "app-5", "the radio isn't chosen yet", &[]),
        ),
        ("app-173", 19, closed("done", "merged")),
        ("app-46", 20, created()),
        (
            "app-46",
            20,
            placed(None, "app-21", "the gate needs the numbers", &[]),
        ),
        ("app-47", 21, created()),
        (
            "app-47",
            21,
            placed(None, "app-22", "created under app-22", &[]),
        ),
        ("app-48", 21, created()),
        (
            "app-48",
            21,
            placed(None, "app-22", "created under app-22", &[]),
        ),
        (
            "app-31",
            22,
            placed(
                Some("app-3"),
                "app-4",
                "nothing to update before Phase 3",
                &[],
            ),
        ),
        ("app-39", 22, closed("wontfix", "the tags push now")),
    ];
    let mut out = Vec::new();
    for (n, (task, day, (verb, before, after))) in (1..).zip(all) {
        let mut rev = Revision::FIRST;
        for _ in 0..n {
            rev = rev.next().unwrap();
        }
        let at: Timestamp = format!("2026-12-{day}T10:00:00Z").parse().unwrap();
        let entry = HistoryEntry {
            id: format!("ev{n}").parse().unwrap(),
            task: Some(EventTask {
                id: task.parse().unwrap(),
                position: HistoryPosition {
                    task_rev: rev,
                    seq: 0,
                },
            }),
            actor: Actor::Agent("mac:orchestrator".parse().unwrap()),
            verb,
            before: Some(before).filter(|side| !side.is_null()),
            after: Some(after),
            at,
        };
        out.extend(PlanEvent::of(&entry).unwrap());
    }
    out
}
