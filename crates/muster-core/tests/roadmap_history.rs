//! A project's plan as it was on a date, and what has changed since, worked out from the tasks as
//! they are and from their own events (docs/living-roadmap.md, "What the plan looked like on a
//! date"). `muster-store`'s tests compare whole random histories with the plans that were shown.

use std::collections::BTreeSet;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    Actor, DisplayStatus, DriftKind, EventTask, EventVerb, HistoryEntry, HistoryPosition, Link,
    LinkKind, Outcome, PhaseState, PlanChange, PlanChangeKind, PlanEvent, PlanFacts, PlanHistory,
    PlanReason, PlanRun, PlanTask, PlanTime, PlanView, Priority, Rank, Revision, Roadmap,
    RoadmapError, RoadmapNode, SystemActor, TaskId, TaskKind, Title, dated_roadmap,
};
use serde_json::{Value, json};

fn now() -> Timestamp {
    "2026-12-30T12:00:00Z".parse().unwrap()
}

fn days_ago(days: i64) -> Timestamp {
    now() - SignedDuration::from_hours(24 * days)
}

/// `app-7`.
fn id(n: u32) -> TaskId {
    format!("app-{n}").parse().unwrap()
}

/// A plan as it is now, and what has happened to its tasks. The root is `app-1`, and `app-2` and
/// `app-3` are phases with a gate.
struct Past(PlanHistory);

impl Past {
    fn new() -> Self {
        let mut past = Self(PlanHistory {
            facts: PlanFacts {
                project: "app".parse().unwrap(),
                root: Some(id(1)),
                other_roots: BTreeSet::new(),
                tasks: Vec::new(),
                links: Vec::new(),
                cut: BTreeSet::new(),
                truncated: false,
            },
            events: Vec::new(),
            unread: BTreeSet::new(),
        });
        for (n, parent) in [(1, None), (2, Some(1)), (3, Some(1))] {
            let epic = past.task(n, parent);
            epic.kind = TaskKind::Epic;
            epic.display = DisplayStatus::Waiting;
            epic.acceptance = vec![format!("{n} holds")];
        }
        past
    }

    fn named(&mut self, id: TaskId, parent: Option<TaskId>) -> &mut PlanTask {
        let n = id.number.get();
        self.0.facts.tasks.push(PlanTask {
            title: Title::new(format!("Task {n}")).unwrap(),
            id,
            kind: TaskKind::Task,
            priority: Priority::DEFAULT,
            created_at: days_ago(300) + SignedDuration::from_secs(i64::from(n)),
            updated_at: now(),
            parent,
            rank: None,
            serves: None,
            display: DisplayStatus::Ready,
            outcome: None,
            defer_until: None,
            acceptance: Vec::new(),
            holder: None,
            blocked_on: None,
            run: None,
            asks_person: 0,
        });
        self.0.facts.tasks.last_mut().unwrap()
    }

    fn task(&mut self, n: u32, parent: Option<u32>) -> &mut PlanTask {
        self.named(id(n), parent.map(id))
    }

    fn closed(&mut self, n: u32, parent: Option<u32>, outcome: Outcome) {
        let task = self.task(n, parent);
        task.display = DisplayStatus::Closed;
        task.outcome = Some(outcome);
    }

    /// Something that happened to a task, after all that is here already.
    fn event(&mut self, task: &TaskId, days: i64, verb: EventVerb, before: Value, after: Value) {
        let mut rev = Revision::FIRST;
        for _ in &self.0.events {
            rev = rev.next().unwrap();
        }
        let entry = HistoryEntry {
            id: format!("ev{}", self.0.events.len()).parse().unwrap(),
            task: Some(EventTask {
                id: task.clone(),
                position: HistoryPosition {
                    task_rev: rev,
                    seq: 0,
                },
            }),
            actor: Actor::Agent("mac:orch".parse().unwrap()),
            verb,
            before: Some(before).filter(|side| !side.is_null()),
            after: Some(after).filter(|side| !side.is_null()),
            at: days_ago(days),
        };
        let event = PlanEvent::of(&entry).unwrap();
        self.0.events.push(event.unwrap());
    }

    fn placed(&mut self, n: u32, days: i64, from: Option<u32>, to: Option<u32>) {
        let (from, to) = (from.map(id), to.map(id));
        let after = json!({"parent": to, "rank": null, "reason": format!("moved {n}")});
        let before = json!({"parent": from, "rank": null});
        self.event(&id(n), days, EventVerb::Placed, before, after);
    }

    fn created(&mut self, n: u32, days: i64) {
        let after = json!({"status": "open", "title": "New", "kind": "task"});
        self.event(&id(n), days, EventVerb::Created, Value::Null, after);
    }

    fn close(&mut self, n: u32, days: i64, outcome: &str, report: &str) {
        let after = json!({"status": "closed", "outcome": outcome, "report": report});
        let before = json!({"status": "open"});
        self.event(&id(n), days, EventVerb::Closed, before, after);
    }

    fn view(&self, under: Option<u32>, time: PlanTime) -> Result<Roadmap, RoadmapError> {
        let view = PlanView::Plan {
            under: under.map(id),
            closed: true,
        };
        dated_roadmap(&self.0.facts, &self.0, &view, time, now())
    }

    fn at(&self, days: i64) -> Roadmap {
        self.view(None, PlanTime::At(days_ago(days))).unwrap()
    }

    fn since(&self, days: i64) -> Roadmap {
        self.view(None, PlanTime::Since(days_ago(days))).unwrap()
    }
}

fn numbers(nodes: &[RoadmapNode]) -> Vec<u32> {
    nodes.iter().map(|n| n.id.number.get()).collect()
}

fn node(plan: &Roadmap, n: u32) -> &RoadmapNode {
    plan.nodes.iter().find(|t| t.id == id(n)).unwrap()
}

fn kinds(changes: &[PlanChange]) -> Vec<(PlanChangeKind, u32)> {
    let of = |c: &PlanChange| (c.kind, c.task.id.number.get());
    changes.iter().map(of).collect()
}

/// Each field that an event tells of is as it was before the first event after the date, and an
/// event on the date itself has happened.
#[test]
fn what_an_event_changed_is_taken_back() {
    let mut past = Past::new();
    let task = past.task(4, Some(2));
    task.title = Title::new("New title").unwrap();
    task.defer_until = Some(now() + SignedDuration::from_hours(24));
    task.display = DisplayStatus::Deferred;
    past.closed(5, Some(2), Outcome::Done);
    let phase = id(2);
    let edited = EventVerb::Edited;
    for (days, from, to) in [(20, "First", "Second"), (10, "Second", "New title")] {
        let (from, to) = (json!({"title": from}), json!({"title": to}));
        past.event(&id(4), days, edited, from, to);
    }
    let (first, second) = (json!({"priority": 0}), json!({"priority": 2}));
    past.event(&id(5), 10, edited, first, second);
    let (no, yes) = (
        json!({"acceptance": []}),
        json!({"acceptance": ["2 holds"]}),
    );
    past.event(&phase, 10, edited, no, yes);
    let (no, yes) = (json!({"defer_until": null}), json!({"defer_until": now()}));
    past.event(&id(4), 10, EventVerb::Deferred, no, yes);
    past.close(5, 10, "done", "");

    let title = |plan: &Roadmap| node(plan, 4).title.as_str().to_owned();
    assert_eq!(title(&past.at(21)), "First");
    assert_eq!(title(&past.at(20)), "Second");
    assert_eq!(title(&past.at(10)), "New title");
    let then = past.at(11);
    assert_eq!(then.at, Some(days_ago(11)));
    assert_eq!(node(&then, 2).phase, Some(PhaseState::Standing));
    assert_eq!(node(&then, 2).gate, Vec::<String>::new());
    assert_eq!(node(&then, 4).display, DisplayStatus::Ready);
    assert_eq!(node(&then, 4).defer_until, None);
    assert_eq!(node(&then, 5).display, DisplayStatus::Ready);
    assert_eq!(node(&then, 5).outcome, None);
    // Of priority 0 then, so before the older one.
    assert_eq!(then.next[0].id, id(5));
    let after = past.at(10);
    assert_eq!(node(&after, 2).phase, Some(PhaseState::UnderWay));
    assert_eq!(node(&after, 4).display, DisplayStatus::Deferred);
    assert_eq!(node(&after, 5).outcome, Some(Outcome::Done));
}

#[test]
fn a_task_is_where_it_was_and_one_created_since_isnt_there() {
    let mut past = Past::new();
    past.task(4, Some(3)).rank = Some(Rank::new("i").unwrap());
    past.task(5, Some(2));
    past.task(6, None);
    past.task(7, Some(2));
    past.placed(4, 10, Some(2), Some(3));
    past.created(5, 10);
    past.placed(5, 10, None, Some(2));
    // As `unlink` and `link` told of it before there was `placed`.
    let link = |from: u32, to: u32| json!({"kind": "parent_of", "from": id(from), "to": id(to)});
    let (unlinked, linked) = (EventVerb::Unlinked, EventVerb::Linked);
    past.event(&id(6), 10, unlinked, link(3, 6), Value::Null);
    past.event(&id(7), 10, linked, Value::Null, link(2, 7));
    // The other end of a link says nothing of where that one is.
    past.event(&id(3), 10, unlinked, link(3, 6), Value::Null);

    let then = past.at(11);
    assert_eq!(numbers(&then.nodes), [2, 4, 3, 6]);
    assert_eq!(node(&then, 4).position.unwrap().of, 1);
    assert_eq!(numbers(&then.unplaced), [7]);
    assert_eq!(numbers(&past.at(10).nodes), [2, 5, 7, 3, 4]);
    // A part of it, which the roadmap may not have had yet.
    let only = past.view(Some(2), PlanTime::At(days_ago(11))).unwrap();
    assert_eq!(numbers(&only.nodes), [2, 4]);
    for (n, error) in [
        (5, RoadmapError::NotInRoadmap(id(5))),
        (7, RoadmapError::NotInRoadmap(id(7))),
        (99, RoadmapError::NoTask(id(99))),
    ] {
        let found = past.view(Some(n), PlanTime::At(days_ago(11)));
        assert_eq!(found.unwrap_err(), error);
    }
}

/// A root can be named again, and then the first event after the date says which it was.
#[test]
fn the_root_is_the_one_that_was_named_then() {
    let mut past = Past::new();
    let other = past.task(4, None);
    other.kind = TaskKind::Epic;
    past.task(5, Some(4));
    for (n, days, before) in [(1, 30, None), (4, 20, Some(1)), (1, 10, Some(4))] {
        let after = json!({"root": id(n), "reason": "r"});
        let before = json!({"root": before.map(id)});
        past.event(&id(n), days, EventVerb::Placed, before, after);
    }
    let root = |days: i64| past.at(days).root.map(|root| root.id);
    assert_eq!(root(31), None);
    assert_eq!(past.at(31).nodes, []);
    assert_eq!(root(25), Some(id(1)));
    assert_eq!(root(15), Some(id(4)));
    assert_eq!(numbers(&past.at(15).nodes), [5]);
    assert_eq!(root(5), Some(id(1)));
}

/// Whether a task was ready is judged as it is now: by its blockers and its parent's deferral then.
#[test]
fn a_task_waits_for_what_it_waited_for_then() {
    use DisplayStatus::{OnPerson, Ready, Waiting};

    let mut past = Past::new();
    past.closed(4, Some(2), Outcome::Done);
    for n in [5, 6, 7, 8] {
        past.task(n, Some(2));
    }
    past.task(9, Some(3));
    past.task(10, None).serves = Some(id(8));
    let blocks = |from, to| json!({"kind": "blocks", "from": id(from), "to": id(to)});
    let link = |from, to| Link::new(LinkKind::Blocks, id(from), id(to)).unwrap();
    past.0.facts.links = vec![link(4, 5), link(5, 6)];
    past.close(4, 10, "done", "");
    past.event(&id(6), 10, EventVerb::Linked, Value::Null, blocks(5, 6));
    past.event(&id(7), 10, EventVerb::Unlinked, blocks(5, 7), Value::Null);
    let deferred = json!({"defer_until": now()});
    let verb = EventVerb::Deferred;
    past.event(&id(3), 10, verb, deferred, json!({"defer_until": null}));
    let blocked = json!({"status": "blocked", "blocked": {"on": "person", "reason": "which?"}});
    let open = json!({"status": "open"});
    past.event(&id(5), 5, EventVerb::Unblocked, blocked, open);

    let display = |days: i64| {
        let plan = past.at(days);
        [5, 6, 7, 8, 9].map(|n| node(&plan, n).display)
    };
    // 8 has an audit open, so it waits for that.
    assert_eq!(display(11), [OnPerson, Ready, Waiting, Waiting, Waiting]);
    assert_eq!(display(10), [OnPerson, Waiting, Ready, Waiting, Ready]);
    assert_eq!(display(5), [Ready, Waiting, Ready, Waiting, Ready]);
    assert_eq!(node(&past.at(11), 3).phase, Some(PhaseState::Later));
    assert_eq!(past.at(11).on_person, 1);
}

/// That a task was claimed is known of then, and makes its phase one under way. Who held it, at
/// which step and when it had last changed aren't.
#[test]
fn nothing_says_who_was_at_work() {
    let mut past = Past::new();
    past.task(4, Some(2));
    let later = past.task(5, Some(3));
    later.display = DisplayStatus::Claimed;
    later.holder = Some("mac:w".parse().unwrap());
    later.run = Some(PlanRun {
        step: "build".into(),
        round: 1,
        past_first: false,
    });
    for task in &mut past.0.facts.tasks {
        task.updated_at = days_ago(40);
    }
    past.closed(6, Some(2), Outcome::Done);
    past.task(7, None).asks_person = 1;
    let link = Link::new(LinkKind::RelatesTo, id(7), id(4)).unwrap();
    past.0.facts.links.push(link);
    let is = past.view(None, PlanTime::Now).unwrap();
    for kind in [DriftKind::Stale, DriftKind::Ahead] {
        assert!(is.drift_counts.contains_key(&kind), "{kind:?}");
    }
    assert_eq!((is.in_flight, is.on_person), (1, 1));

    let then = past.at(1);
    assert_eq!((then.in_flight, then.on_person), (0, 0));
    assert_eq!(node(&then, 5).display, DisplayStatus::Claimed);
    assert_eq!(node(&then, 3).phase, Some(PhaseState::UnderWay));
    assert_eq!(node(&then, 3).progress.unwrap().held, 0);
    assert_eq!(
        (&node(&then, 5).holder, &node(&then, 5).run),
        (&None, &None)
    );
    let drift: Vec<DriftKind> = then.drift.iter().map(|d| d.kind).collect();
    assert_eq!(drift, [DriftKind::Unplaced]);
    assert_eq!(then.drift_counts.len(), 1);
    assert_eq!((&then.drift[0].about, &then.drift[0].epic), (&None, &None));
    // No later than the date, which is all that is known.
    assert_eq!(node(&past.at(50), 4).updated_at, days_ago(50));
    assert_eq!(node(&then, 4).updated_at, days_ago(40));
}

/// Each kind of change, with who, when and why, and each epic's count of what it gained.
#[test]
fn what_has_changed_since_a_date_is_listed_by_kind() {
    use PlanChangeKind::{Added, Done, Dropped, Moved, Replaced};

    let mut past = Past::new();
    past.task(4, Some(3));
    past.task(5, Some(2));
    past.task(6, None);
    past.closed(7, Some(2), Outcome::Superseded);
    past.closed(8, Some(2), Outcome::Wontfix);
    past.closed(9, Some(2), Outcome::Done);
    past.closed(10, Some(2), Outcome::Superseded);
    past.task(11, Some(2));
    past.placed(4, 9, Some(2), None);
    past.placed(4, 8, None, Some(3));
    past.created(5, 7);
    let replaces = json!({"parent": id(2), "reason": "split", "replaces": [id(7)]});
    let verb = EventVerb::Placed;
    past.event(&id(5), 7, verb, json!({"parent": null}), replaces);
    past.placed(6, 6, Some(2), None);
    past.close(7, 7, "superseded", "split");
    past.close(8, 5, "wontfix", &"x".repeat(1_200));
    past.close(9, 4, "done", "a long report");
    past.close(10, 3, "superseded", "void");
    // Only another rank, as when a neighbour moves.
    past.placed(11, 2, Some(2), Some(2));

    let plan = past.since(10);
    assert_eq!(plan.since, Some(days_ago(10)));
    assert_eq!(
        kinds(&plan.changes),
        [
            (Added, 5),
            (Moved, 6),
            (Moved, 4),
            (Replaced, 7),
            (Dropped, 10),
            (Dropped, 8),
            (Done, 9)
        ]
    );
    let of = |n: usize| &plan.changes[n];
    let named = |task: &Option<muster_core::NamedTask>| {
        let task = task.as_ref();
        task.map(|t| t.id.number.get())
    };
    assert_eq!((named(&of(0).from), named(&of(0).to)), (None, Some(2)));
    assert_eq!(of(0).reason.as_deref(), Some("split"));
    assert_eq!((named(&of(1).from), named(&of(1).to)), (Some(2), None));
    // From where it was on the date, by the last of its moves.
    assert_eq!((named(&of(2).from), named(&of(2).to)), (Some(2), Some(3)));
    assert_eq!(of(2).at, days_ago(8));
    assert_eq!(of(3).with[0].id, id(5));
    assert_eq!(of(3).reason.as_deref(), Some("split"));
    let reason = of(5).reason.as_ref().unwrap();
    assert_eq!(reason.len(), PlanReason::MAX_CHARS);
    assert_eq!(of(6).reason, None);
    assert_eq!(of(6).actor, Actor::Agent("mac:orch".parse().unwrap()));

    let added = |plan: &Roadmap, n: u32| node(plan, n).progress.unwrap().added;
    assert_eq!((added(&plan, 2), added(&plan, 3)), (Some(1), Some(1)));
    assert_eq!(plan.current.unwrap().progress.added, Some(1));
    assert_eq!(past.at(10).nodes[0].progress.unwrap().added, None);
    // A part has the changes to what is under it or was.
    let only = past.view(Some(3), PlanTime::Since(days_ago(10))).unwrap();
    assert_eq!(kinds(&only.changes), [(Moved, 4)]);
    // Nothing has happened since the last event, which the date itself is the time of.
    assert_eq!(past.since(2).changes, []);
}

/// An epic that came or went is named, and not each task that came with it.
#[test]
fn what_moved_with_its_epic_isnt_named() {
    let mut past = Past::new();
    past.task(4, Some(2)).kind = TaskKind::Epic;
    past.task(5, Some(4));
    past.task(6, None).kind = TaskKind::Epic;
    past.task(7, Some(6));
    past.placed(4, 5, None, Some(2));
    past.placed(6, 5, Some(3), None);
    // Something else happened to both.
    for n in [5, 7] {
        let (from, to) = (json!({"title": "Old"}), json!({"title": "New"}));
        past.event(&id(n), 5, EventVerb::Edited, from, to);
    }
    let plan = past.since(10);
    assert_eq!(
        kinds(&plan.changes),
        [(PlanChangeKind::Added, 4), (PlanChangeKind::Moved, 6)]
    );
    assert_eq!(node(&plan, 2).progress.unwrap().added, Some(1));
}

/// What there was no time to read is left out, and the answer says so, rather than shown as it is
/// now or called new.
#[test]
fn a_task_whose_events_werent_read_is_left_out() {
    let mut past = Past::new();
    past.task(4, Some(2));
    past.0.unread = [id(4)].into();
    let then = past.at(10);
    assert_eq!(numbers(&then.nodes), [2, 3]);
    assert!(then.truncated && node(&then, 2).progress.unwrap().cut);
    let plan = past.since(10);
    assert!(plan.truncated);
    assert_eq!(plan.changes, []);
    assert_eq!(node(&plan, 2).progress.unwrap().added, Some(0));

    // Asked for by itself it isn't said to have been elsewhere, and nor is what is under it.
    past.task(5, Some(4));
    for (n, error) in [
        (4, RoadmapError::NotAllRead(id(4))),
        (5, RoadmapError::NotAllRead(id(5))),
        (99, RoadmapError::NoTask(id(99))),
    ] {
        let found = past.view(Some(n), PlanTime::At(days_ago(10)));
        assert_eq!(found.unwrap_err(), error);
    }
    assert!(past.view(Some(2), PlanTime::At(days_ago(10))).is_ok());
}

/// Another project's task that came into the plan since wasn't in it. Of one that isn't under
/// anything of this project's now, where it was isn't told, since no store can find them all.
#[test]
fn another_projects_task_is_followed_from_where_it_is_now() {
    let mut past = Past::new();
    let other = |n: u32| -> TaskId { format!("lib-{n}").parse().unwrap() };
    past.named(other(1), Some(id(2)));
    past.named(other(2), None);
    for (n, from, to) in [(1, None, Some(id(2))), (2, Some(id(2)), None)] {
        let after = json!({"parent": to, "reason": "r"});
        let verb = EventVerb::Placed;
        past.event(&other(n), 5, verb, json!({"parent": from}), after);
    }
    assert_eq!(numbers(&past.at(10).nodes), [2, 3]);
    let plan = past.since(10);
    let changes = plan.changes.iter().map(|c| (c.kind, c.task.id.clone()));
    let changes: Vec<_> = changes.collect();
    assert_eq!(changes, [(PlanChangeKind::Added, other(1))]);
}

/// A plan reads only the events that may change it, and refuses one that isn't what stores write.
#[test]
fn an_event_says_what_a_plan_reads_of_it() {
    let entry = |verb, before: Value| HistoryEntry {
        id: "ev1".parse().unwrap(),
        task: Some(EventTask {
            id: id(4),
            position: HistoryPosition {
                task_rev: Revision::FIRST,
                seq: 0,
            },
        }),
        actor: Actor::System(SystemActor::Reaper),
        verb,
        before: Some(before),
        after: None,
        at: now(),
    };
    for verb in [EventVerb::NoteAdded, EventVerb::StepPassed] {
        let event = PlanEvent::of(&entry(verb, json!({"title": 7}))).unwrap();
        assert_eq!(event, None, "{verb:?}");
    }
    assert!(PlanEvent::of(&entry(EventVerb::Edited, json!({"title": 7}))).is_err());
    let link = |kind: &str| json!({"kind": kind, "from": id(5), "to": id(4)});
    let (placed, unlinked) = (EventVerb::Placed, EventVerb::Unlinked);
    for (verb, before, back, is_over) in [
        (placed, json!({"parent": id(2), "rank": "i"}), id(2), true),
        (placed, json!({"root": id(3)}), id(3), true),
        (unlinked, link("parent_of"), id(5), true),
        (unlinked, link("blocks"), id(5), false),
    ] {
        let event = PlanEvent::of(&entry(verb, before)).unwrap().unwrap();
        assert_eq!(event.brings_back().collect::<Vec<_>>(), [&back]);
        assert_eq!(event.was_under().count(), usize::from(is_over));
    }
}
