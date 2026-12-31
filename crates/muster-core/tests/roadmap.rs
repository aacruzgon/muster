//! A project's roadmap: what is worked out of a plan, and what a change to it writes
//! (docs/living-roadmap.md).

use std::collections::{BTreeMap, BTreeSet};

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    Adopt, DEFAULT_GATE, Destination, DisplayStatus, Drift, DriftKind, Link, LinkKind, Outcome,
    PhaseState, PlanFacts, PlanReason, PlanRun, PlanTask, PlanView, Position, Priority, Rank,
    Roadmap, RoadmapChange, RoadmapDecision, RoadmapError, RoadmapRequest, RootEpic, Spot, Status,
    TaskId, TaskKind, Title, decide_roadmap, place_of, plan_order, roadmap,
};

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

fn ids(ns: &[u32]) -> Vec<TaskId> {
    ns.iter().copied().map(id).collect()
}

fn numbers<'a>(ids: impl IntoIterator<Item = &'a TaskId>) -> Vec<u32> {
    ids.into_iter().map(|id| id.number.get()).collect()
}

/// A plan under construction: task `n` is older than `n + 1`, so siblings with no rank come in
/// the order of their numbers.
struct Board(PlanFacts);

impl Board {
    /// A project whose roadmap's root is `app-1`.
    fn new() -> Self {
        let mut board = Self(PlanFacts {
            project: "app".parse().unwrap(),
            root: Some(id(1)),
            other_roots: BTreeSet::new(),
            tasks: Vec::new(),
            links: Vec::new(),
            cut: BTreeSet::new(),
            truncated: false,
        });
        board.epic(1, None);
        board
    }

    fn task(&mut self, n: u32, parent: Option<u32>) -> &mut PlanTask {
        self.0.tasks.push(PlanTask {
            id: id(n),
            title: Title::new(format!("Task {n}")).unwrap(),
            kind: TaskKind::Task,
            priority: Priority::DEFAULT,
            created_at: days_ago(300) + SignedDuration::from_secs(i64::from(n)),
            updated_at: now(),
            parent: parent.map(id),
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
        self.0.tasks.last_mut().unwrap()
    }

    fn epic(&mut self, n: u32, parent: Option<u32>) -> &mut PlanTask {
        let epic = self.task(n, parent);
        epic.kind = TaskKind::Epic;
        epic.display = DisplayStatus::Waiting;
        epic
    }

    /// A phase with a gate.
    fn phase(&mut self, n: u32) -> &mut PlanTask {
        let phase = self.epic(n, Some(1));
        phase.acceptance.push(format!("phase {n} holds"));
        phase
    }

    fn get(&mut self, n: u32) -> &mut PlanTask {
        let found = self.0.tasks.iter_mut().find(|t| t.id == id(n));
        found.unwrap()
    }

    fn blocks(&mut self, from: u32, to: u32) {
        self.link(LinkKind::Blocks, from, to);
    }

    fn link(&mut self, kind: LinkKind, from: u32, to: u32) {
        let link = Link::new(kind, id(from), id(to)).unwrap();
        self.0.links.push(link);
    }

    fn read(&self) -> Roadmap {
        let whole = PlanView::Plan {
            under: None,
            closed: true,
        };
        roadmap(&self.0, &whole, now()).unwrap()
    }

    fn state_of(&self, n: u32) -> PhaseState {
        let nodes = self.read().nodes;
        nodes.iter().find(|t| t.id == id(n)).unwrap().phase.unwrap()
    }

    fn drift(&self, kind: DriftKind) -> Vec<(u32, Option<u32>)> {
        let about = |d: &Drift| d.about.as_ref().map(|t| t.number.get());
        let drift = self.read().drift;
        let of_kind = drift.iter().filter(|d| d.kind == kind);
        of_kind.map(|d| (d.task.number.get(), about(d))).collect()
    }

    fn decide(&self, changes: Vec<RoadmapChange>) -> Result<RoadmapDecision, RoadmapError> {
        decide_roadmap(&self.0, &id(900), &request(changes), None, now())
    }

    /// Decides the changes and writes them.
    fn change(&mut self, changes: Vec<RoadmapChange>) -> RoadmapDecision {
        let decision = self.decide(changes).unwrap();
        apply(&mut self.0, &decision);
        decision
    }

    fn under(&self, parent: u32) -> Vec<u32> {
        numbers(&siblings(&self.0, &id(parent)))
    }
}

fn close(task: &mut PlanTask, outcome: Outcome) {
    task.outcome = Some(outcome);
    task.display = DisplayStatus::Closed;
}

fn hold(task: &mut PlanTask) {
    task.holder = Some("mac:w1".parse().unwrap());
    task.display = DisplayStatus::Claimed;
}

fn request(changes: Vec<RoadmapChange>) -> RoadmapRequest {
    RoadmapRequest {
        reason: PlanReason::new("the radio isn't chosen yet").unwrap(),
        changes,
    }
}

fn place(task: u32, to: Destination) -> RoadmapChange {
    RoadmapChange::Place { task: id(task), to }
}

fn replace(old: &[u32], with: &[u32]) -> RoadmapChange {
    RoadmapChange::Replace {
        old: ids(old),
        with: ids(with),
    }
}

/// The order the design gives siblings, written out again: by rank, then `ready`'s.
fn siblings(facts: &PlanFacts, parent: &TaskId) -> Vec<TaskId> {
    let mut found: Vec<&PlanTask> = facts
        .tasks
        .iter()
        .filter(|t| t.parent.as_ref() == Some(parent))
        .collect();
    found.sort_by_key(|t| {
        let rank = t.rank.clone();
        (rank.is_none(), rank, t.priority, t.created_at, t.id.clone())
    });
    found.into_iter().map(|t| t.id.clone()).collect()
}

fn at<'a>(facts: &'a mut PlanFacts, id: &TaskId) -> &'a mut PlanTask {
    facts.tasks.iter_mut().find(|t| t.id == *id).unwrap()
}

/// Writes a decision as a store does: each record it names, and nothing else.
fn apply(facts: &mut PlanFacts, decision: &RoadmapDecision) {
    if let Some(root) = &decision.root {
        assert_eq!(root.before, facts.root);
        if root.created {
            let mut made = Board::new().0.tasks.remove(0);
            made.id = root.epic.id.clone();
            made.title = root.epic.title.clone();
            made.created_at = now();
            facts.tasks.push(made);
        }
        facts.root = Some(root.epic.id.clone());
    }
    for placed in &decision.placed {
        let task = at(facts, &placed.task);
        let was = Spot {
            parent: task.parent.clone(),
            rank: task.rank.clone(),
        };
        assert_eq!(placed.before, was, "{}", placed.task);
        task.parent.clone_from(&placed.after.parent);
        task.rank.clone_from(&placed.after.rank);
    }
    for id in &decision.gated {
        at(facts, id).acceptance = vec![DEFAULT_GATE.to_owned()];
    }
    for link in &decision.links {
        assert!(!facts.links.contains(link), "{link:?} is there already");
        facts.links.push(link.clone());
    }
    for id in &decision.closed {
        close(at(facts, id), Outcome::Superseded);
    }
}

#[test]
fn a_phases_state_is_the_first_that_holds() {
    let mut b = Board::new();
    close(b.phase(2), Outcome::Done);
    // Closed as `done` with no criteria, it has passed all the same.
    close(b.epic(3, Some(1)), Outcome::Done);
    close(b.phase(4), Outcome::Wontfix);
    b.phase(5).defer_until = Some(now() + SignedDuration::from_secs(1));
    b.epic(6, Some(1));
    b.phase(7);
    b.phase(8);
    // Later usually has no criteria: deferred comes before standing.
    b.epic(9, Some(1)).defer_until = Some(now() + SignedDuration::from_secs(1));
    for (phase, want) in [
        (2, PhaseState::Passed),
        (3, PhaseState::Passed),
        (4, PhaseState::Dropped),
        (5, PhaseState::Later),
        (6, PhaseState::Standing),
        (7, PhaseState::ToCome),
        (8, PhaseState::ToCome),
        (9, PhaseState::Later),
    ] {
        assert_eq!(b.state_of(phase), want, "app-{phase}");
    }
    // Work puts a phase under way: a task closed as done, however deep, or one that is claimed.
    b.epic(20, Some(7));
    close(b.task(21, Some(20)), Outcome::Wontfix);
    assert_eq!(b.state_of(7), PhaseState::ToCome);
    close(b.get(21), Outcome::Done);
    assert_eq!(b.state_of(7), PhaseState::UnderWay);
    b.task(22, Some(8));
    let audit = b.task(23, None);
    audit.serves = Some(id(22));
    hold(audit);
    assert_eq!(b.state_of(8), PhaseState::UnderWay);
    // Later whose date has come reads by the rules below it: with no criteria it is standing.
    b.get(5).defer_until = Some(now());
    b.get(5).acceptance.clear();
    assert_eq!(b.state_of(5), PhaseState::Standing);
}

#[test]
fn the_current_phase_is_the_first_with_a_gate_still_to_pass() {
    let mut b = Board::new();
    b.epic(2, Some(1));
    close(b.phase(3), Outcome::Done);
    close(b.phase(4), Outcome::Superseded);
    b.phase(5);
    b.phase(6);
    let read = b.read();
    let current = read.current.unwrap();
    assert_eq!((current.phase.id, current.number), (id(5), 2));
    assert_eq!((current.state, read.gates), (PhaseState::ToCome, 3));
    // Every gate passed, and then no phase with one.
    close(b.get(5), Outcome::Done);
    close(b.get(6), Outcome::Done);
    let read = b.read();
    assert_eq!((read.current, read.gates), (None, 3));
    let mut b = Board::new();
    b.epic(2, Some(1));
    let read = b.read();
    assert_eq!((read.current, read.gates), (None, 0));
}

#[test]
fn progress_counts_tasks_and_neither_epics_nor_what_runs_made() {
    let mut b = Board::new();
    b.phase(2);
    b.epic(3, Some(2));
    close(b.task(4, Some(3)), Outcome::Done);
    close(b.task(5, Some(3)), Outcome::Superseded);
    hold(b.task(6, Some(3)));
    b.task(7, Some(2)).display = DisplayStatus::Waiting;
    b.task(8, Some(2));
    for (n, held) in [(9, false), (10, true)] {
        let audit = b.task(n, None);
        audit.serves = Some(id(7));
        if held {
            hold(audit);
        } else {
            close(audit, Outcome::Done);
        }
    }
    b.0.cut.insert(id(3));
    let read = b.read();
    let of = |n| {
        let node = read.nodes.iter().find(|t| t.id == id(n)).unwrap();
        let p = node.progress.unwrap();
        (p.done, p.dropped, p.open, p.held, p.cut)
    };
    // app-7 is held through its audit.
    assert_eq!(of(2), (1, 1, 3, 2, true));
    assert_eq!(of(3), (1, 1, 1, 1, true));
    assert_eq!((read.open, read.in_flight), (4, 2));
    assert!(read.truncated);
    // What runs made has no line of its own, and isn't work nobody placed.
    assert_eq!(
        numbers(read.nodes.iter().map(|t| &t.id)),
        [2, 3, 4, 5, 6, 7, 8]
    );
    assert_eq!(read.unplaced, []);
}

#[test]
fn siblings_come_by_rank_then_as_ready_lists_them() {
    let mut b = Board::new();
    b.phase(2);
    b.task(3, Some(2));
    b.task(4, Some(2)).priority = Priority::URGENT;
    b.task(5, Some(2)).rank = Some(Rank::new("k").unwrap());
    b.task(6, Some(2)).rank = Some(Rank::new("b").unwrap());
    let read = b.read();
    assert_eq!(numbers(read.nodes.iter().map(|t| &t.id)), [2, 6, 5, 4, 3]);
    let last = read.nodes.last().unwrap();
    assert_eq!(last.position, Some(Position { at: 4, of: 4 }));
    assert_eq!(last.depth, 2);
}

#[test]
fn a_view_leaves_closed_work_out_unless_asked_and_can_be_of_one_epic() {
    let mut b = Board::new();
    close(b.phase(2), Outcome::Done);
    close(b.task(3, Some(2)), Outcome::Done);
    b.phase(4);
    close(b.epic(5, Some(4)), Outcome::Wontfix);
    b.task(6, Some(5));
    close(b.epic(7, Some(4)), Outcome::Done);
    b.task(8, None);
    let show = |under: Option<u32>, closed| {
        let under = under.map(id);
        let read = roadmap(&b.0, &PlanView::Plan { under, closed }, now());
        read.map(|r| numbers(r.nodes.iter().map(|t| &t.id)))
    };
    // Phases always, and a closed epic with open work under it.
    assert_eq!(show(None, false), Ok(vec![2, 4, 5, 6]));
    assert_eq!(show(None, true), Ok(vec![2, 3, 4, 5, 6, 7]));
    assert_eq!(show(Some(5), false), Ok(vec![5, 6]));
    assert_eq!(show(Some(7), false), Ok(vec![7]));
    assert_eq!(show(Some(1), true), show(None, true));
    assert_eq!(show(Some(8), false), Err(RoadmapError::NotInRoadmap(id(8))));
    assert_eq!(show(Some(9), false), Err(RoadmapError::NoTask(id(9))));
    // The summary has the counts and none of the lists.
    let whole = b.read();
    let summary = roadmap(&b.0, &PlanView::Summary, now()).unwrap();
    assert_eq!(whole.unplaced.len(), 1);
    assert_eq!(summary.drift_counts, whole.drift_counts);
    assert_eq!(summary.current, whole.current);
    assert!(summary.nodes.is_empty() && summary.unplaced.is_empty() && summary.drift.is_empty());
}

#[test]
fn a_project_with_no_roadmap_has_its_counts_and_what_is_next() {
    let mut b = Board::new();
    b.0.root = None;
    b.task(2, Some(1));
    b.task(3, None).display = DisplayStatus::OnPerson;
    b.get(3).asks_person = 2;
    let read = b.read();
    assert_eq!((read.root, read.current), (None, None));
    assert_eq!((read.open, read.on_person), (2, 3));
    assert_eq!(numbers(read.next.iter().map(|t| &t.id)), [2]);
    assert_eq!(
        (read.nodes, read.unplaced, read.drift),
        (vec![], vec![], vec![])
    );
}

#[test]
fn ready_work_comes_in_plan_order() {
    let mut b = Board::new();
    b.phase(2);
    b.epic(3, Some(2));
    b.task(4, Some(3));
    b.task(5, Some(2)).display = DisplayStatus::Waiting;
    b.task(6, None).serves = Some(id(5));
    b.phase(7).defer_until = Some(now() + SignedDuration::from_secs(1));
    b.epic(8, Some(7));
    // Under Later, though not directly: `ready` lists it and this order leaves it out.
    b.task(9, Some(8));
    b.task(10, None);
    b.task(11, None).priority = Priority::URGENT;
    b.task(12, Some(8)).priority = Priority::URGENT;
    b.task(13, None).priority = Priority::try_from(1).unwrap();
    // Urgent first, wherever it is; then the plan, an audit in the place of what it is of; then
    // the rest.
    assert_eq!(numbers(&plan_order(&b.0, now())), [12, 11, 4, 6, 13, 10]);
    let _ = b.change(vec![place(5, Destination::Before(id(3)))]);
    assert_eq!(numbers(&plan_order(&b.0, now()))[2..4], [6, 4]);
    // The audit comes before what it is of, so that work is finished before more is started.
    b.get(5).display = DisplayStatus::Ready;
    assert_eq!(numbers(&plan_order(&b.0, now()))[2..5], [6, 5, 4]);
    b.get(5).display = DisplayStatus::Waiting;
    // Another project's task under an epic here is in the plan, and isn't this one's to take.
    let mut other = b.get(4).clone();
    other.id = "uwb-3".parse().unwrap();
    b.0.tasks.push(other);
    assert_eq!(plan_order(&b.0, now()).len(), 6);
    assert_eq!(b.read().nodes.len(), 9);
}

#[test]
fn a_task_knows_its_place() {
    let mut b = Board::new();
    b.phase(2);
    b.epic(3, Some(2));
    close(b.task(4, Some(3)), Outcome::Done);
    b.task(5, Some(3));
    b.task(6, Some(3));
    b.task(7, None);
    b.task(8, None).serves = Some(id(5));
    let place = place_of(&b.0, &id(5)).unwrap();
    assert_eq!(numbers(place.path.iter().map(|t| &t.id)), [2, 3]);
    assert_eq!(place.position, Position { at: 2, of: 3 });
    let before = place.before.unwrap();
    assert_eq!(
        (before.task.id, before.outcome),
        (id(4), Some(Outcome::Done))
    );
    assert_eq!(before.status, Status::Closed);
    assert_eq!(place.after.unwrap().task.id, id(6));
    assert_eq!(place.gate, ["phase 2 holds"]);
    let phase = place_of(&b.0, &id(2)).unwrap();
    assert_eq!((phase.path, phase.gate.len()), (vec![], 1));
    assert_eq!((phase.before, phase.after), (None, None));
    // The root, what is unplaced, what a run made, and what doesn't exist have none.
    for n in [1, 7, 8, 99] {
        assert_eq!(place_of(&b.0, &id(n)), None, "app-{n}");
    }
}

#[test]
fn unplaced_work_is_named_with_the_epic_it_may_belong_to() {
    let mut b = Board::new();
    b.phase(2);
    b.epic(3, Some(2));
    b.task(4, Some(3));
    b.task(5, None);
    b.task(6, None);
    b.link(LinkKind::RelatesTo, 5, 4);
    b.blocks(6, 2);
    b.task(7, Some(8));
    b.epic(8, None);
    close(b.task(9, None), Outcome::Done);
    // Another project's roadmap has these.
    b.0.other_roots.insert("uwb-1".parse().unwrap());
    let mut other = b.get(1).clone();
    other.id = "uwb-1".parse().unwrap();
    b.0.tasks.push(other);
    b.task(10, None).parent = Some("uwb-1".parse().unwrap());
    let read = b.read();
    assert_eq!(numbers(read.unplaced.iter().map(|t| &t.id)), [5, 6, 7, 8]);
    let suggested: Vec<_> = read
        .drift
        .iter()
        .filter(|d| d.kind == DriftKind::Unplaced)
        .map(|d| (d.about.clone(), d.epic.clone()))
        .collect();
    assert_eq!(
        suggested,
        [
            (Some(id(4)), Some(id(3))),
            (Some(id(2)), Some(id(2))),
            (None, None),
            (None, None)
        ]
    );
    assert_eq!(read.drift_counts[&DriftKind::Unplaced], 4);
}

#[test]
fn an_epic_that_is_done_or_empty_or_closed_over_open_work_is_drift() {
    let mut b = Board::new();
    b.phase(2);
    b.epic(3, Some(2));
    close(b.task(4, Some(3)), Outcome::Done);
    b.epic(5, Some(2));
    close(b.epic(6, Some(2)), Outcome::Done);
    b.task(7, Some(6));
    // A standing phase is never done.
    b.epic(8, Some(1));
    close(b.task(9, Some(8)), Outcome::Done);
    assert_eq!(b.drift(DriftKind::DoneButOpen), [(3, None)]);
    assert_eq!(b.drift(DriftKind::Empty), [(5, None)]);
    assert_eq!(b.drift(DriftKind::OpenUnderClosed), [(7, Some(6))]);
    // Of an epic that wasn't read whole, neither is known.
    b.0.cut.extend(ids(&[3, 5]));
    assert_eq!(b.drift(DriftKind::DoneButOpen), []);
    assert_eq!(b.drift(DriftKind::Empty), []);
    b.0.cut.clear();
    // Once what is under it is closed, the phase is done but open too.
    for n in [3, 5, 7] {
        close(b.get(n), Outcome::Done);
    }
    assert_eq!(b.drift(DriftKind::DoneButOpen), [(2, None)]);
}

#[test]
fn work_that_doesnt_move_for_14_days_is_stale() {
    let mut b = Board::new();
    b.phase(2);
    hold(b.task(3, Some(2)));
    b.epic(4, Some(2));
    b.task(5, Some(4));
    close(b.task(6, Some(4)), Outcome::Done);
    b.task(7, Some(2));
    let old = |b: &mut Board, ns: &[u32]| {
        for n in ns {
            b.get(*n).updated_at = days_ago(14);
        }
    };
    old(&mut b, &[2, 3, 4, 5, 6, 7]);
    // The held one isn't, and neither is the phase it is in. The epic is named, not its task.
    assert_eq!(b.drift(DriftKind::Stale), [(4, None), (7, None)]);
    // A nanosecond short of 14 days isn't stale; and an epic is as new as the newest under it, a
    // closed task included.
    b.get(7).updated_at = days_ago(14) + SignedDuration::from_nanos(1);
    b.get(6).updated_at = days_ago(1);
    assert_eq!(b.drift(DriftKind::Stale), [(5, None)]);
    // So is one with an audit that moved. One that is held holds what it serves.
    old(&mut b, &[6, 7]);
    b.task(8, None).serves = Some(id(5));
    assert_eq!(b.drift(DriftKind::Stale), [(7, None)]);
    old(&mut b, &[8]);
    hold(b.get(8));
    assert_eq!(b.drift(DriftKind::Stale), [(7, None)]);
    // What is deferred waits on purpose.
    b.get(7).defer_until = Some(now() + SignedDuration::from_secs(1));
    assert_eq!(b.drift(DriftKind::Stale), []);
}

#[test]
fn only_where_work_has_started_is_anything_stale() {
    let mut b = Board::new();
    b.phase(2).updated_at = days_ago(30);
    b.task(3, Some(2)).updated_at = days_ago(30);
    b.epic(4, Some(1)).updated_at = days_ago(30);
    b.task(5, Some(4)).updated_at = days_ago(30);
    assert_eq!(b.drift(DriftKind::Stale), []);
    let done = b.task(6, Some(4));
    close(done, Outcome::Done);
    done.updated_at = days_ago(20);
    assert_eq!(b.state_of(4), PhaseState::Standing);
    assert_eq!(b.drift(DriftKind::Stale), [(4, None)]);
}

#[test]
fn work_ahead_of_its_phase_or_out_of_order_is_said_and_not_refused() {
    let mut b = Board::new();
    b.phase(2);
    b.task(3, Some(2));
    b.phase(4);
    b.task(5, Some(4)).display = DisplayStatus::Waiting;
    b.epic(6, Some(1));
    hold(b.task(7, Some(6)));
    let audit = b.task(8, None);
    audit.serves = Some(id(5));
    hold(audit);
    // A standing phase has no gate to be ahead of.
    assert_eq!(b.drift(DriftKind::Ahead), [(5, Some(4))]);
    b.get(3).display = DisplayStatus::Waiting;
    assert_eq!(b.drift(DriftKind::Ahead), []);

    b.task(9, None);
    b.blocks(5, 3);
    b.blocks(3, 5);
    b.blocks(9, 5);
    // An epic waits for what is under it, which is no matter of order.
    b.blocks(5, 4);
    assert_eq!(b.drift(DriftKind::Order), [(3, Some(5)), (5, Some(9))]);
    close(b.get(9), Outcome::Done);
    assert_eq!(b.drift(DriftKind::Order), [(3, Some(5))]);
}

#[test]
fn a_place_writes_ranks_only_as_far_as_it_must() {
    let mut b = Board::new();
    b.phase(2);
    for n in 3..=6 {
        b.task(n, Some(2));
    }
    // To the front: nothing before it, so nothing else is written.
    let decision = b.change(vec![place(5, Destination::Before(id(3)))]);
    assert_eq!(b.under(2), [5, 3, 4, 6]);
    assert_eq!(numbers(decision.placed.iter().map(|p| &p.task)), [5]);
    assert_eq!(decision.placed[0].from_phase, Some(id(2)));
    // After 4: 3 and 4 get their ranks first.
    let decision = b.change(vec![place(5, Destination::After(id(4)))]);
    assert_eq!(b.under(2), [3, 4, 5, 6]);
    let placed: Vec<_> = decision
        .placed
        .iter()
        .map(|p| (p.task.number.get(), p.named))
        .collect();
    assert_eq!(placed, [(3, false), (4, false), (5, true)]);
    // It is there: there is nothing to write.
    for to in [Destination::After(id(4)), Destination::Before(id(6))] {
        assert!(b.decide(vec![place(5, to)]).unwrap().is_empty());
    }
    // To the end, and once more.
    let _ = b.change(vec![place(3, Destination::Under(id(2)))]);
    assert_eq!(b.under(2), [4, 5, 6, 3]);
    let again = b.decide(vec![place(3, Destination::Under(id(2)))]);
    assert!(again.unwrap().is_empty());
    // Out, which leaves no rank behind, and once more.
    let _ = b.change(vec![place(3, Destination::Out)]);
    assert_eq!(
        (b.get(3).parent.clone(), b.get(3).rank.clone()),
        (None, None)
    );
    assert!(
        b.decide(vec![place(3, Destination::Out)])
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_task_moved_twice_has_one_event_from_where_it_was_to_where_it_is() {
    let mut b = Board::new();
    b.phase(2);
    b.phase(3);
    b.task(4, Some(2));
    let decision = b.change(vec![
        place(4, Destination::Under(id(3))),
        place(4, Destination::Out),
    ]);
    assert_eq!(decision.placed.len(), 1);
    let rev_of = |id: &TaskId| Ok::<_, ()>(10 + id.number.get());
    let why = PlanReason::new("why").unwrap();
    let (before, after) = decision.placed[0].event(&why, rev_of).unwrap();
    // The epic it left has no event, so this one gives its revision.
    assert_eq!(
        before,
        serde_json::json!({"parent": "app-2", "rank": null, "parent_rev": 12})
    );
    assert_eq!(
        after,
        serde_json::json!({"parent": null, "rank": null, "reason": "why"})
    );
    let there_and_back = vec![
        place(3, Destination::Out),
        place(3, Destination::Under(id(1))),
    ];
    // A phase with a rank now where it had none: that is a change.
    assert_eq!(b.change(there_and_back).placed.len(), 2);
    assert_eq!(b.under(1), [2, 3]);
}

#[test]
fn closed_work_keeps_out_of_the_way_unless_it_is_named() {
    let mut b = Board::new();
    b.phase(2);
    close(b.task(3, Some(2)), Outcome::Done);
    b.task(4, Some(2));
    close(b.task(5, Some(2)), Outcome::Done);
    b.task(6, None);
    b.task(7, None);
    let decision = b.change(vec![place(6, Destination::Under(id(2)))]);
    assert_eq!(numbers(decision.placed.iter().map(|p| &p.task)), [4, 6]);
    assert_eq!(b.under(2), [4, 6, 3, 5]);
    let _ = b.change(vec![place(7, Destination::After(id(5)))]);
    assert_eq!(b.under(2), [4, 6, 5, 7, 3]);
}

#[test]
fn a_place_that_cant_be_is_refused() {
    use Destination::{After, Before, Out, Under};

    let mut b = Board::new();
    b.phase(2);
    b.epic(3, Some(2));
    b.task(4, Some(3));
    b.task(5, None);
    let mut theirs = b.get(3).clone();
    theirs.id = "uwb-1".parse().unwrap();
    theirs.parent = None;
    let mut elsewhere = b.get(5).clone();
    elsewhere.id = "uwb-2".parse().unwrap();
    let mut root = theirs.clone();
    root.id = "uwb-3".parse().unwrap();
    b.0.other_roots.insert(root.id.clone());
    let (their_epic, their_task, their_root) =
        (theirs.id.clone(), elsewhere.id.clone(), root.id.clone());
    b.0.tasks.extend([theirs, elsewhere, root]);
    let move_to = |task: &TaskId, to| {
        let task = task.clone();
        b.decide(vec![RoadmapChange::Place { task, to }])
    };
    for (task, to, want) in [
        (id(99), Out, RoadmapError::NoTask(id(99))),
        (id(4), Under(id(99)), RoadmapError::NoTask(id(99))),
        (id(4), Under(id(5)), RoadmapError::NotAnEpic(id(5))),
        (id(4), Before(id(5)), RoadmapError::NoPlace(id(5))),
        (id(4), After(id(1)), RoadmapError::NoPlace(id(1))),
        (id(4), After(id(4)), RoadmapError::BesideItself(id(4))),
        (id(2), Under(id(3)), RoadmapError::Cycle(id(2))),
        (id(3), Under(id(3)), RoadmapError::Cycle(id(3))),
        (id(1), Under(id(2)), RoadmapError::IsRoot(id(1))),
        (id(1), Out, RoadmapError::IsRoot(id(1))),
        (
            their_root.clone(),
            Under(id(2)),
            RoadmapError::IsRoot(their_root),
        ),
        (
            their_task.clone(),
            Under(their_epic.clone()),
            RoadmapError::Elsewhere {
                task: their_task.clone(),
                parent: their_epic.clone(),
            },
        ),
    ] {
        assert_eq!(move_to(&task, to), Err(want));
    }
    // One project's task may go under another's epic, either way.
    assert!(move_to(&their_task, Under(id(2))).is_ok());
    assert!(move_to(&id(5), Under(their_epic)).is_ok());
}

#[test]
fn a_change_the_orchestrator_was_granted_is_never_refused() {
    let mut b = Board::new();
    b.phase(2);
    b.phase(3);
    hold(b.task(4, Some(2)));
    b.task(5, Some(2)).run = Some(PlanRun {
        step: "ci".into(),
        round: 2,
        past_first: true,
    });
    close(b.phase(6), Outcome::Done);
    // Held work, work with a run, work into a phase that passed: all of it moves.
    let decision = b.change(vec![
        place(4, Destination::Under(id(3))),
        place(5, Destination::Under(id(6))),
        place(3, Destination::Before(id(2))),
    ]);
    assert_eq!(b.under(3), [4]);
    assert_eq!(b.under(1)[..2], [3, 2]);
    assert_eq!(decision.placed[0].to_phase, Some(id(3)));
    // A worker's request is the one thing it can see.
    let asked = request(vec![place(4, Destination::Out)]);
    let refused = decide_roadmap(&b.0, &id(900), &asked, Some("rex-agent"), now());
    assert_eq!(
        refused,
        Err(RoadmapError::Launched {
            launcher: "rex-agent".into()
        })
    );
}

#[test]
fn starting_a_roadmap_adopts_epics_in_order_and_gates_the_open_ones() {
    let mut b = Board::new();
    b.0.root = None;
    b.0.tasks.clear();
    close(b.epic(2, None), Outcome::Done);
    b.epic(3, None).priority = Priority::URGENT;
    b.epic(4, None).acceptance.push("it holds".into());
    b.epic(5, None).defer_until = Some(now() + SignedDuration::from_secs(1));
    b.epic(6, Some(3));
    b.task(7, None);
    let init = |adopt| RoadmapChange::Root {
        epic: RootEpic::New(Title::new("App").unwrap()),
        adopt,
    };
    let mut all = Board(b.0.clone());
    let decision = all.change(vec![init(Adopt::All)]);
    let root = decision.root.unwrap();
    assert_eq!((root.epic.id, root.created), (id(900), true));
    assert_eq!(all.under(900), [3, 2, 4, 5]);
    // The closed one, the deferred one and the one with criteria are left as they are.
    assert_eq!(decision.gated, ids(&[3]));
    assert_eq!(decision.standing, []);
    assert_eq!(all.read().current.unwrap().phase.id, id(3));

    let decision = b.change(vec![init(Adopt::These(ids(&[4, 6])))]);
    assert_eq!(b.under(900), [4, 6]);
    assert_eq!(decision.gated, ids(&[6]));
    let gate = &b.read().nodes[1].gate;
    assert_eq!(gate, &["every task under this phase is closed"]);
    // An epic put under the root with no criteria is a standing phase, and the answer says so.
    let decision = b.change(vec![place(3, Destination::Under(id(900)))]);
    assert_eq!(decision.standing, ids(&[3]));
    assert_eq!(b.state_of(3), PhaseState::Standing);
}

#[test]
fn a_root_can_be_changed_for_another_and_adopts_more_later() {
    let mut b = Board::new();
    b.phase(2);
    b.epic(3, None);
    b.epic(4, None);
    let name = |epic, adopt| RoadmapChange::Root {
        epic: RootEpic::Existing(id(epic)),
        adopt,
    };
    // The same root, with one more phase: no root to write.
    let decision = b.change(vec![name(1, Adopt::These(ids(&[3])))]);
    assert_eq!(decision.root, None);
    assert_eq!(b.under(1), [2, 3]);
    // Another: the old one isn't adopted, so its phases stay its own.
    let decision = b.change(vec![name(4, Adopt::All)]);
    let root = decision.root.as_ref().unwrap();
    assert_eq!((&root.epic.id, &root.before), (&id(4), &Some(id(1))));
    let (before, after) = root.event(&PlanReason::new("why").unwrap());
    assert_eq!(before, serde_json::json!({"root": "app-1"}));
    assert_eq!(after, serde_json::json!({"root": "app-4", "reason": "why"}));
    assert_eq!(decision.placed, []);
    assert_eq!(b.under(1), [2, 3]);
    // Named, it is adopted.
    let _ = b.change(vec![name(4, Adopt::These(ids(&[1])))]);
    assert_eq!(b.under(4), [1]);

    b.task(5, None);
    let mut theirs = b.get(3).clone();
    theirs.id = "uwb-1".parse().unwrap();
    let their_id = theirs.id.clone();
    theirs.parent = None;
    b.0.tasks.push(theirs);
    for (epic, adopt, want) in [
        (id(5), vec![], RoadmapError::NotAnEpic(id(5))),
        (
            their_id.clone(),
            vec![],
            RoadmapError::RootElsewhere(their_id),
        ),
        (id(4), vec![5], RoadmapError::NotAnEpic(id(5))),
        (id(4), vec![1, 1], RoadmapError::NamedTwice(id(1))),
        (id(4), vec![4], RoadmapError::IsRoot(id(4))),
        (
            id(2),
            vec![],
            RoadmapError::RootHasParent {
                task: id(2),
                parent: id(1),
            },
        ),
    ] {
        let change = RoadmapChange::Root {
            epic: RootEpic::Existing(epic),
            adopt: Adopt::These(ids(&adopt)),
        };
        assert_eq!(b.decide(vec![change]), Err(want));
    }
    let twice = vec![name(4, Adopt::All), name(4, Adopt::All)];
    assert_eq!(b.decide(twice), Err(RoadmapError::TwoRoots));
}

#[test]
fn a_split_and_a_merge_carry_the_links_over_and_take_the_place() {
    let mut b = Board::new();
    b.phase(2);
    for n in 3..=5 {
        b.task(n, Some(2));
    }
    b.epic(6, Some(1));
    b.task(7, None);
    b.task(8, Some(6));
    close(b.task(9, None), Outcome::Done);
    b.task(10, None);
    b.blocks(3, 4);
    b.blocks(9, 4);
    b.blocks(4, 5);
    b.blocks(4, 7);
    b.link(LinkKind::RelatesTo, 8, 4);
    let decision = b.change(vec![replace(&[4], &[7, 8])]);
    // 7 takes 4's place and 8 keeps its own. 4 waited for 3 and 5 waited for 4: so it is with
    // both. 9 is closed, so nothing waits for it, and 7's own wait for 4 goes.
    assert_eq!(b.under(2), [3, 7, 4, 5]);
    assert_eq!(b.under(6), [8]);
    let links: Vec<_> = decision
        .links
        .iter()
        .map(|l| (l.kind(), l.from().number.get(), l.to().number.get()))
        .collect();
    assert_eq!(
        links,
        [
            (LinkKind::Blocks, 3, 7),
            (LinkKind::Blocks, 7, 5),
            (LinkKind::Blocks, 3, 8),
            (LinkKind::Blocks, 8, 5),
            (LinkKind::RelatesTo, 4, 7),
        ]
    );
    assert_eq!(decision.closed, ids(&[4]));
    // Each new task says what it replaces, the one that didn't move too.
    let events: Vec<_> = decision
        .placed
        .iter()
        .filter(|p| p.named)
        .map(|p| (p.task.number.get(), numbers(&p.replaces)))
        .collect();
    assert_eq!(events, [(7, vec![4]), (8, vec![4])]);
    let last = decision.placed.last().unwrap();
    let rev = |_: &TaskId| Ok::<_, ()>(7);
    let (_, after) = last.event(&request(vec![]).reason, rev).unwrap();
    assert_eq!(after["replaces"], serde_json::json!(["app-4"]));
    assert_eq!(after["parent_rev"], 7);
    // One that can't be read is an error, and never an event without it.
    let unread = last.event(&request(vec![]).reason, |_| Err("unread"));
    assert_eq!(unread, Err("unread"));

    // Several into one, the links between them aside.
    b.blocks(7, 8);
    let decision = b.change(vec![replace(&[7, 8], &[10])]);
    assert_eq!(b.under(2), [3, 10, 7, 4, 5]);
    assert_eq!(decision.closed, ids(&[7, 8]));
    let blocks = decision
        .links
        .iter()
        .filter(|l| l.kind() == LinkKind::Blocks);
    let blocks: Vec<_> = blocks.map(|l| numbers([l.from(), l.to()])).collect();
    assert_eq!(blocks, [[3, 10], [10, 5]]);
}

#[test]
fn a_replace_that_would_lose_work_is_refused() {
    let mut b = Board::new();
    b.phase(2);
    for n in 3..=5 {
        b.task(n, Some(2));
    }
    hold(b.task(6, Some(2)));
    let run = |past_first| {
        Some(PlanRun {
            step: if past_first { "ci" } else { "build" }.into(),
            round: 1,
            past_first,
        })
    };
    b.task(7, Some(2)).run = run(true);
    b.epic(8, Some(2));
    b.epic(9, Some(8));
    b.task(10, Some(9));
    close(b.task(11, Some(2)), Outcome::Done);
    b.blocks(4, 3);
    b.blocks(3, 5);
    for (old, with, want) in [
        (&[][..], &[3][..], RoadmapError::ReplacesNothing),
        (&[3], &[], RoadmapError::ReplacesNothing),
        (&[3], &[3], RoadmapError::NamedTwice(id(3))),
        (&[1], &[3], RoadmapError::IsRoot(id(1))),
        (&[3], &[1], RoadmapError::IsRoot(id(1))),
        (&[11], &[3], RoadmapError::Closed(id(11))),
        (&[3], &[11], RoadmapError::Closed(id(11))),
        (&[8], &[3], RoadmapError::HasOpenTasks(id(8))),
        (
            &[6],
            &[3],
            RoadmapError::Held {
                task: id(6),
                holder: "mac:w1".parse().unwrap(),
            },
        ),
        (
            &[7],
            &[3],
            RoadmapError::RunUnderWay {
                task: id(7),
                step: "ci".into(),
            },
        ),
    ] {
        assert_eq!(b.decide(vec![replace(old, with)]), Err(want));
    }
    // 4 blocks 3, which blocks 5, which blocks 7: 7 can't take 4's links over.
    b.blocks(5, 7);
    b.get(7).run = run(false);
    let refused = b.decide(vec![replace(&[4], &[7])]);
    assert_eq!(refused, Err(RoadmapError::Cycle(id(7))));
    // A run still at its first step, and a task somebody holds in place of another, are fine.
    assert!(b.decide(vec![replace(&[7], &[6])]).is_ok());
}

#[test]
fn a_request_is_bounded_and_all_or_nothing() {
    let mut b = Board::new();
    b.phase(2);
    for n in 3..503 {
        b.task(n, Some(2));
    }
    b.task(600, None);
    b.task(601, None);
    assert_eq!(b.decide(vec![]), Err(RoadmapError::NoChange));
    let many = vec![place(3, Destination::Before(id(4))); 101];
    assert_eq!(b.decide(many.clone()), Err(RoadmapError::TooManyChanges));
    assert!(b.decide(many[1..].to_vec()).is_ok());
    // 499 siblings before it get a rank, and it makes 500; one more is too many.
    let to = |n| vec![place(600, Destination::Before(id(n)))];
    assert_eq!(b.decide(to(502)).unwrap().placed.len(), 500);
    let end = vec![place(600, Destination::Under(id(2)))];
    let refused = b.decide(end).unwrap_err();
    let RoadmapError::TooManyUnranked { first, .. } = &refused else {
        panic!("{refused}");
    };
    assert_eq!(
        refused.to_string(),
        "500 tasks before that place under app-2 have no rank yet, and a change writes at most \
         500 tasks: place app-600 before app-3, the first one there"
    );
    // What it says to do instead writes one task.
    let instead = b.decide(vec![place(600, Destination::Before(first.clone()))]);
    assert_eq!(instead.unwrap().placed.len(), 1);
    let all: Vec<u32> = (3..503).collect();
    let swap = b.decide(vec![replace(&all, &[600])]);
    assert_eq!(swap, Err(RoadmapError::TooManyWrites));
    // The second change is refused, so there is no first.
    let mut second = to(3);
    second.push(place(601, Destination::Before(id(99_999))));
    assert_eq!(b.decide(second), Err(RoadmapError::NoTask(id(99_999))));
    // A gap with no room left says which neighbour to move.
    b.get(3).rank = Some(Rank::new("a").unwrap());
    b.get(4).rank = Some(Rank::new(format!("a{}1", "0".repeat(126))).unwrap());
    let refused = b.decide(to(4)).unwrap_err();
    assert!(
        matches!(&refused, RoadmapError::NoRoom { beside, .. } if *beside == id(3)),
        "{refused}"
    );
}

#[test]
fn a_reason_is_1_to_1000_characters() {
    assert!(PlanReason::new(" ").is_err());
    assert!(PlanReason::new("é".repeat(1_000)).is_ok());
    assert!(PlanReason::new("é".repeat(1_001)).is_err());
    assert!(serde_json::from_str::<PlanReason>(r#""""#).is_err());
}

#[test]
fn a_change_to_one_plan_leaves_another_projects_alone() {
    let mut b = Board::new();
    b.phase(2);
    b.task(3, Some(2));
    let [epic, first, second, ours]: [TaskId; 4] =
        ["uwb-1", "uwb-2", "uwb-3", "uwb-4"].map(|s| s.parse().unwrap());
    for (id, of, parent) in [
        (&epic, 2, None),
        (&first, 3, Some(&epic)),
        (&second, 3, Some(&epic)),
        (&ours, 3, Some(&id(2))),
    ] {
        let mut task = b.get(of).clone();
        task.id = id.clone();
        task.parent = parent.cloned();
        b.0.tasks.push(task);
    }
    let out = |task: &TaskId| RoadmapChange::Place {
        task: task.clone(),
        to: Destination::Out,
    };
    let swap = |old: &TaskId, new: &TaskId| RoadmapChange::Replace {
        old: vec![old.clone()],
        with: vec![new.clone()],
    };
    for change in [out(&first), swap(&first, &second), swap(&first, &id(3))] {
        let refused = Err(RoadmapError::NotTheProjects(first.clone()));
        assert_eq!(b.decide(vec![change]), refused);
    }
    // Under an epic here, it is in this plan.
    assert!(b.decide(vec![out(&ours)]).is_ok());
    assert!(b.decide(vec![swap(&ours, &id(3))]).is_ok());
}

#[test]
fn a_replace_adds_at_most_500_links() {
    let mut b = Board::new();
    b.phase(2);
    for n in 3..60 {
        b.task(n, Some(2));
    }
    let of = |from: u32, count: u32| (from..from + count).collect::<Vec<u32>>();
    let decision = b.decide(vec![replace(&of(3, 20), &of(23, 25))]).unwrap();
    assert_eq!(decision.links.len(), 500);
    let more = b.decide(vec![replace(&of(3, 20), &of(23, 26))]);
    assert_eq!(more, Err(RoadmapError::TooManyLinks));
    // The limit is the request's, not each change's, and the links carried over count too.
    let two = vec![replace(&of(3, 20), &of(23, 25)), replace(&[48], &[49])];
    assert_eq!(b.decide(two), Err(RoadmapError::TooManyLinks));
    b.blocks(3, 59);
    let carried = b.decide(vec![replace(&of(3, 20), &of(23, 25))]);
    assert_eq!(carried, Err(RoadmapError::TooManyLinks));
}

#[test]
fn a_cycle_through_a_link_of_the_same_request_is_refused() {
    let mut b = Board::new();
    b.phase(2);
    for n in 3..7 {
        b.task(n, Some(2));
    }
    b.blocks(3, 5);
    b.blocks(6, 4);
    // 4 takes over blocking 5, and 5 blocking 4: either is fine alone.
    let (first, second) = (replace(&[3], &[4]), replace(&[6], &[5]));
    assert!(b.decide(vec![first.clone()]).is_ok());
    assert!(b.decide(vec![second.clone()]).is_ok());
    let both = b.decide(vec![first, second]);
    assert_eq!(both, Err(RoadmapError::Cycle(id(5))));
}

#[test]
fn a_place_beside_a_task_is_under_whatever_that_is_under() {
    // `link` lets a task be a parent, and the order under one is kept as under an epic.
    let mut b = Board::new();
    b.phase(2);
    b.task(3, Some(2));
    b.task(4, Some(3));
    b.task(5, Some(2));
    let refused = b.decide(vec![place(5, Destination::Under(id(3)))]);
    assert_eq!(refused, Err(RoadmapError::NotAnEpic(id(3))));
    let decision = b.change(vec![place(5, Destination::Before(id(4)))]);
    assert_eq!(decision.placed.last().unwrap().after.parent, Some(id(3)));
}

#[test]
fn what_a_change_says_of_phases_is_of_epics_under_a_root() {
    // With no root, an epic taken out is under nothing, as the root is.
    let mut b = Board::new();
    b.0.root = None;
    b.epic(2, Some(1));
    let decision = b.decide(vec![place(2, Destination::Out)]).unwrap();
    assert_eq!(decision.standing, []);
    // Naming its epic the root makes a phase of it that no change moved.
    let decision = b.change(vec![RoadmapChange::Root {
        epic: RootEpic::Existing(id(1)),
        adopt: Adopt::These(vec![]),
    }]);
    assert_eq!(b.state_of(2), PhaseState::Standing);
    assert_eq!(decision.standing, ids(&[2]));
    assert!(decision.titles.contains_key(&id(2)));
    // A task directly under the root is in no phase, and isn't one.
    b.task(3, Some(2));
    let decision = b.change(vec![place(3, Destination::Under(id(1)))]);
    let moved = decision.placed.last().unwrap();
    assert_eq!((&moved.from_phase, &moved.to_phase), (&Some(id(2)), &None));
}

#[test]
fn an_epic_with_open_work_under_a_closed_one_isnt_replaced() {
    let mut b = Board::new();
    b.phase(2);
    b.epic(3, Some(2));
    close(b.epic(4, Some(3)), Outcome::Done);
    b.task(5, Some(4));
    b.task(6, Some(2));
    let refused = b.decide(vec![replace(&[3], &[6])]);
    assert_eq!(refused, Err(RoadmapError::HasOpenTasks(id(3))));
}

#[test]
fn nothing_is_ahead_in_a_closed_phase_and_nothing_is_order_of_the_root() {
    let mut b = Board::new();
    b.phase(2);
    b.task(3, Some(2));
    close(b.phase(4), Outcome::Done);
    hold(b.task(5, Some(4)));
    assert_eq!(b.drift(DriftKind::Ahead), []);
    b.task(6, None);
    b.blocks(6, 1);
    assert_eq!(b.drift(DriftKind::Order), []);
}

#[test]
fn a_link_to_a_task_the_store_didnt_read_is_carried_over() {
    let mut b = Board::new();
    b.phase(2);
    b.task(3, Some(2));
    b.task(4, Some(2));
    b.blocks(3, 5);
    let decision = b.decide(vec![replace(&[3], &[4])]).unwrap();
    let kept = Link::new(LinkKind::Blocks, id(4), id(5)).unwrap();
    assert!(decision.links.contains(&kept), "5 would no longer wait");
}

#[test]
fn a_task_with_no_rank_gets_one_where_it_is() {
    let mut b = Board::new();
    b.phase(2);
    b.task(3, Some(2));
    b.task(4, Some(2));
    let decision = b.change(vec![place(4, Destination::Under(id(2)))]);
    assert_eq!(numbers(decision.placed.iter().map(|p| &p.task)), [3, 4]);
    // Another priority no longer moves it.
    b.get(4).priority = Priority::URGENT;
    assert_eq!(b.under(2), [3, 4]);
    // From directly under the root, it comes from no phase.
    b.task(5, Some(1));
    let decision = b.change(vec![place(5, Destination::Under(id(2)))]);
    let moved = decision.placed.last().unwrap();
    assert_eq!((&moved.from_phase, &moved.to_phase), (&None, &Some(id(2))));
}

#[test]
fn a_place_counts_only_the_siblings_it_ranks() {
    let mut b = Board::new();
    b.phase(2);
    let mut last = None;
    for n in 3..503 {
        let rank = Rank::between(last.as_ref(), None).unwrap();
        b.task(n, Some(2)).rank = Some(rank.clone());
        last = Some(rank);
    }
    for n in 503..1003 {
        close(b.task(n, Some(2)), Outcome::Done);
    }
    b.task(1003, Some(2));
    b.task(1004, None);
    let decision = b.decide(vec![place(1004, Destination::Under(id(2)))]);
    assert_eq!(
        numbers(decision.unwrap().placed.iter().map(|p| &p.task)),
        [1003, 1004]
    );
}

#[test]
fn a_task_with_open_work_under_it_isnt_replaced_though_it_is_no_epic() {
    let mut b = Board::new();
    b.phase(2);
    b.task(3, Some(2));
    b.task(4, Some(3));
    b.task(5, Some(2));
    let refused = b.decide(vec![replace(&[3], &[5])]);
    assert_eq!(refused, Err(RoadmapError::HasOpenTasks(id(3))));
}

#[test]
fn a_task_with_only_closed_work_under_it_is_replaced() {
    let mut b = Board::new();
    b.phase(2);
    b.epic(3, Some(2));
    close(b.task(4, Some(3)), Outcome::Done);
    b.task(5, Some(2));
    let decision = b.decide(vec![replace(&[3], &[5])]);
    assert_eq!(decision.unwrap().closed, ids(&[3]));
}

/// The task that a replaced one's run waits on is closed with it, and any other that a run made
/// with its round.
#[test]
fn a_task_that_a_run_made_takes_no_others_place() {
    let mut b = Board::new();
    b.phase(2);
    b.task(3, Some(2));
    b.task(4, Some(2));
    b.task(5, None).serves = Some(id(3));
    for old in [3, 4] {
        let refused = b.decide(vec![replace(&[old], &[5])]);
        assert_eq!(refused, Err(RoadmapError::MadeByARun(id(5))));
    }
    // One may be replaced itself.
    assert!(b.decide(vec![replace(&[5], &[4])]).is_ok());
}

#[test]
fn a_task_is_replaced_once_in_a_request() {
    let mut b = Board::new();
    b.phase(2);
    for n in 3..6 {
        b.task(n, Some(2));
    }
    let twice = vec![replace(&[3], &[4]), replace(&[3], &[5])];
    assert_eq!(b.decide(twice), Err(RoadmapError::Closed(id(3))));
}

/// A fixed-seed xorshift64* generator.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        let drawn = self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32;
        usize::try_from(drawn).unwrap() % n
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    fn pick(&mut self, facts: &PlanFacts) -> TaskId {
        facts.tasks[self.below(facts.tasks.len())].id.clone()
    }

    fn some(&mut self, facts: &PlanFacts, most: usize) -> Vec<TaskId> {
        let count = 1 + self.below(most);
        (0..count).map(|_| self.pick(facts)).collect()
    }

    fn change(&mut self, facts: &PlanFacts) -> RoadmapChange {
        match self.below(20) {
            0 | 1 => RoadmapChange::Root {
                epic: if self.chance(30) {
                    RootEpic::New(Title::new("New root").unwrap())
                } else {
                    RootEpic::Existing(self.pick(facts))
                },
                adopt: if self.chance(30) {
                    Adopt::All
                } else {
                    Adopt::These(self.some(facts, 2))
                },
            },
            2..=5 => RoadmapChange::Replace {
                old: self.some(facts, 2),
                with: self.some(facts, 2),
            },
            _ => {
                let other = self.pick(facts);
                RoadmapChange::Place {
                    task: self.pick(facts),
                    to: match self.below(7) {
                        0..3 => Destination::Under(other),
                        3 | 4 => Destination::Before(other),
                        5 => Destination::After(other),
                        _ => Destination::Out,
                    },
                }
            }
        }
    }

    /// A project of 24 tasks, a third of them epics, some closed, held or with a run.
    fn board(&mut self) -> PlanFacts {
        let mut b = Board::new();
        for n in 2..=24_u32 {
            // Only under an earlier epic, so there is no cycle to begin with.
            let under: Vec<u32> =
                b.0.tasks
                    .iter()
                    .filter(|t| t.kind == TaskKind::Epic)
                    .map(|t| t.id.number.get())
                    .collect();
            let parent = self.chance(75).then(|| under[self.below(under.len())]);
            let priority = Priority::try_from(u8::try_from(self.below(3)).unwrap()).unwrap();
            let task = if self.chance(33) {
                b.epic(n, parent)
            } else {
                b.task(n, parent)
            };
            task.priority = priority;
            match self.below(8) {
                0 => close(task, Outcome::Done),
                1 if task.kind != TaskKind::Epic => hold(task),
                2 => {
                    task.run = Some(PlanRun {
                        step: "ci".into(),
                        round: 1,
                        past_first: true,
                    });
                }
                _ => {}
            }
        }
        for _ in 0..12 {
            // Only from an earlier task to a later one, for the same reason.
            let (a, z) = (self.below(23), self.below(23));
            let link = Link::new(
                LinkKind::Blocks,
                b.0.tasks[a.min(z)].id.clone(),
                b.0.tasks[a.max(z) + 1].id.clone(),
            );
            let link = link.unwrap();
            if !b.0.links.contains(&link) {
                b.0.links.push(link);
            }
        }
        b.0
    }
}

/// The tasks a request names.
fn named(request: &RoadmapRequest, was: &PlanFacts) -> BTreeSet<TaskId> {
    let mut found = BTreeSet::new();
    for change in &request.changes {
        match change {
            RoadmapChange::Root { epic, adopt } => {
                if let RootEpic::Existing(id) = epic {
                    found.insert(id.clone());
                }
                match adopt {
                    Adopt::These(ids) => found.extend(ids.iter().cloned()),
                    Adopt::All => found.extend(
                        was.tasks
                            .iter()
                            .filter(|t| t.kind == TaskKind::Epic)
                            .map(|t| t.id.clone()),
                    ),
                }
            }
            RoadmapChange::Place { task, to } => {
                found.insert(task.clone());
                if let Destination::Before(other) | Destination::After(other) = to {
                    found.insert(other.clone());
                }
            }
            RoadmapChange::Replace { old, with } => {
                found.extend(old.iter().chain(with).cloned());
            }
        }
    }
    found
}

fn has_cycle(edges: &BTreeSet<(&TaskId, &TaskId)>) -> bool {
    // Take away what nothing leads to until nothing changes; a cycle is what stays.
    let mut left = edges.clone();
    loop {
        let to: BTreeSet<&TaskId> = left.iter().map(|(_, to)| *to).collect();
        let next: BTreeSet<_> = left
            .iter()
            .filter(|(f, _)| to.contains(f))
            .copied()
            .collect();
        if next.len() == left.len() {
            return !left.is_empty();
        }
        left = next;
    }
}

/// What must hold of a plan after any change.
fn check(facts: &PlanFacts) {
    let all: BTreeSet<&TaskId> = facts.tasks.iter().map(|t| &t.id).collect();
    assert_eq!(all.len(), facts.tasks.len(), "a task is there twice");
    let mut ranks = BTreeSet::new();
    let mut parents = BTreeSet::new();
    for task in &facts.tasks {
        match (&task.parent, &task.rank) {
            (Some(parent), rank) => {
                assert!(all.contains(parent), "{} is under nothing", task.id);
                parents.insert((parent, &task.id));
                if let Some(rank) = rank {
                    assert!(ranks.insert((parent, rank)), "{} shares its rank", task.id);
                }
            }
            (None, rank) => assert_eq!(*rank, None, "{} has a rank and no parent", task.id),
        }
    }
    assert!(!has_cycle(&parents), "a task is under itself");
    let blocks = facts.links.iter().filter(|l| l.kind() == LinkKind::Blocks);
    assert!(
        !has_cycle(&blocks.map(|l| (l.from(), l.to())).collect()),
        "a task blocks itself"
    );
    if let Some(root) = &facts.root {
        let root = facts.tasks.iter().find(|t| t.id == *root).unwrap();
        assert_eq!((root.kind, &root.parent), (TaskKind::Epic, &None));
    }
}

/// The last thing a request asked for is so: the task is where it was to go, with nothing but
/// closed work between it and the place.
fn check_place(facts: &PlanFacts, task: &TaskId, to: &Destination) {
    let find = |id: &TaskId| facts.tasks.iter().find(|t| t.id == *id).unwrap();
    let parent = find(task).parent.as_ref();
    let Some(parent) = parent else {
        assert_eq!(*to, Destination::Out, "{task}");
        return;
    };
    let beside = siblings(facts, parent);
    let at = |id: &TaskId| beside.iter().position(|b| b == id).unwrap();
    let here = at(task);
    let between = match to {
        Destination::Under(epic) => {
            assert_eq!(parent, epic);
            &beside[here + 1..]
        }
        Destination::Before(other) => &beside[here + 1..at(other)],
        Destination::After(other) => &beside[at(other) + 1..here],
        Destination::Out => panic!("{task} is still under {parent}"),
    };
    for id in between {
        assert!(
            find(id).outcome.is_some(),
            "{id} is in the way of {task} {to:?}"
        );
    }
}

/// No sequence of changes loses a task, gives one two parents, or changes the order of open
/// tasks it didn't name. A task goes where it was asked to. What waited for a replaced task, or
/// held it up, does the same with each that replaces it.
#[test]
fn no_sequence_of_changes_loses_a_task_or_reorders_what_it_didnt_name() {
    let mut rng = Rng(0x6d75_7374_6572_3833);
    let mut taken = BTreeMap::new();
    for _ in 0..60 {
        let mut facts = rng.board();
        check(&facts);
        let mut next = 25;
        for _ in 0..30 {
            let count = 1 + rng.below(3);
            let changes: Vec<_> = (0..count).map(|_| rng.change(&facts)).collect();
            let request = request(changes);
            let was = facts.clone();
            let Ok(decision) = decide_roadmap(&was, &id(next), &request, None, now()) else {
                continue;
            };
            apply(&mut facts, &decision);
            check(&facts);
            for change in &request.changes {
                let kind = match change {
                    RoadmapChange::Root { .. } => "root",
                    RoadmapChange::Place { .. } => "place",
                    RoadmapChange::Replace { .. } => "replace",
                };
                *taken.entry(kind).or_insert(0) += 1;
            }
            // Every task is still there, and nothing but a root is new.
            let made = facts.tasks.len() - was.tasks.len();
            let created = decision.root.as_ref().is_some_and(|root| root.created);
            assert_eq!(made, usize::from(created));
            next += u32::from(created);

            let named = named(&request, &was);
            for task in was.tasks.iter().filter(|t| !named.contains(&t.id)) {
                let is = facts.tasks.iter().find(|t| t.id == task.id).unwrap();
                assert_eq!(is.parent, task.parent, "{} moved unnamed", task.id);
                assert_eq!(is.outcome, task.outcome);
            }
            let order = |facts: &PlanFacts, parent: &TaskId| -> Vec<TaskId> {
                let is_open = |id: &TaskId| {
                    let task = was.tasks.iter().find(|t| t.id == *id);
                    task.is_some_and(|t| t.outcome.is_none())
                };
                let mut order = siblings(facts, parent);
                order.retain(|id| !named.contains(id) && is_open(id));
                order
            };
            for parent in was.tasks.iter().map(|t| &t.id) {
                assert_eq!(order(&facts, parent), order(&was, parent), "under {parent}");
            }
            for change in &request.changes {
                let RoadmapChange::Replace { old, with } = change else {
                    continue;
                };
                let is_open = |id: &TaskId| {
                    let task = facts.tasks.iter().find(|t| t.id == *id).unwrap();
                    task.outcome.is_none()
                };
                for link in was.links.iter().filter(|l| l.kind() == LinkKind::Blocks) {
                    let (from, to) = (link.from(), link.to());
                    if [from, to].into_iter().any(|id| with.contains(id)) {
                        continue;
                    }
                    for new in with.iter().filter(|id| is_open(id)) {
                        let kept = if old.contains(from) && is_open(to) {
                            Link::new(LinkKind::Blocks, new.clone(), to.clone())
                        } else if old.contains(to) && is_open(from) {
                            Link::new(LinkKind::Blocks, from.clone(), new.clone())
                        } else {
                            continue;
                        };
                        assert!(facts.links.contains(&kept.unwrap()), "{link:?} by {new}");
                    }
                }
            }
            if let Some(RoadmapChange::Place { task, to }) = request.changes.last() {
                check_place(&facts, task, to);
            }
        }
    }
    // Enough of each was taken for the above to mean something.
    for (kind, least) in [("root", 20), ("place", 300), ("replace", 30)] {
        assert!(taken.get(kind).is_some_and(|n| *n >= least), "{taken:?}");
    }
}

/// What a store reads for a request: what [`PlanFacts`] lists for `decide_roadmap`, and no more.
fn as_listed(all: &PlanFacts, request: &RoadmapRequest) -> PlanFacts {
    let mut named: BTreeSet<TaskId> = all.root.iter().cloned().collect();
    let (mut moved, mut old, mut linked) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    for change in &request.changes {
        match change {
            RoadmapChange::Root { epic, adopt } => {
                if let RootEpic::Existing(id) = epic {
                    named.insert(id.clone());
                }
                let is_top = |t: &&PlanTask| t.kind == TaskKind::Epic && t.parent.is_none();
                match adopt {
                    Adopt::These(ids) => moved.extend(ids.iter().cloned()),
                    Adopt::All => {
                        moved.extend(all.tasks.iter().filter(is_top).map(|t| t.id.clone()));
                    }
                }
            }
            RoadmapChange::Place { task, to } => {
                moved.insert(task.clone());
                if let Destination::Under(id) | Destination::Before(id) | Destination::After(id) =
                    to
                {
                    named.insert(id.clone());
                }
            }
            RoadmapChange::Replace { old: these, with } => {
                old.extend(these.iter().cloned());
                moved.extend(with.iter().cloned());
                linked.extend(these.iter().chain(with).cloned());
            }
        }
    }
    named.extend(moved.iter().chain(&old).cloned());
    let under = |of: &BTreeSet<TaskId>| -> BTreeSet<TaskId> {
        let is_under = |t: &&PlanTask| t.parent.as_ref().is_some_and(|p| of.contains(p));
        let found = all.tasks.iter().filter(is_under);
        found.map(|t| t.id.clone()).collect()
    };
    // What each is under, up to the top, and all directly under each of those and the named.
    let mut parents = named.clone();
    loop {
        let known = parents.len();
        let tasks = all.tasks.iter().filter(|t| parents.contains(&t.id));
        let up: Vec<TaskId> = tasks.filter_map(|t| t.parent.clone()).collect();
        parents.extend(up);
        if parents.len() == known {
            break;
        }
    }
    let mut read = parents.clone();
    read.extend(under(&parents));
    // All that is anywhere under what is replaced, and under what moves beside a replace.
    let mut whole = old.clone();
    if !old.is_empty() {
        whole.extend(moved);
    }
    loop {
        let known = whole.len();
        whole.extend(under(&whole));
        if whole.len() == known {
            break;
        }
    }
    read.extend(whole);
    // The links of both sides with their other ends, and each `blocks` link on a way from them.
    let mut ends: BTreeSet<TaskId> = linked.clone();
    let mut links = BTreeSet::new();
    let key = |l: &Link| (l.kind(), l.from().clone(), l.to().clone());
    for link in &all.links {
        if linked.contains(link.from()) || linked.contains(link.to()) {
            links.insert(key(link));
            read.extend([link.from().clone(), link.to().clone()]);
        }
    }
    loop {
        let known = (links.len(), ends.len());
        for link in all.links.iter().filter(|l| l.kind() == LinkKind::Blocks) {
            if ends.contains(link.from()) {
                links.insert(key(link));
                ends.insert(link.to().clone());
            }
        }
        if (links.len(), ends.len()) == known {
            break;
        }
    }
    let tasks = all.tasks.iter().filter(|t| read.contains(&t.id));
    let kept = all.links.iter().filter(|l| links.contains(&key(l)));
    PlanFacts {
        tasks: tasks.cloned().collect(),
        links: kept.cloned().collect(),
        ..all.clone()
    }
}

/// `found`, and what each of them is under, or serves, up to the top.
fn with_above(all: &PlanFacts, mut found: BTreeSet<TaskId>) -> BTreeSet<TaskId> {
    let mut next: Vec<TaskId> = found.iter().cloned().collect();
    while let Some(id) = next.pop() {
        let task = all.tasks.iter().find(|t| t.id == id).unwrap();
        let up = task.parent.as_ref().or(task.serves.as_ref());
        next.extend(up.filter(|up| found.insert((*up).clone())).cloned());
    }
    found
}

/// What is directly under the same parent as `id`, itself too.
fn beside(all: &PlanFacts, id: &TaskId) -> BTreeSet<TaskId> {
    let task = all.tasks.iter().find(|t| t.id == *id).unwrap();
    let is_beside = |t: &&PlanTask| t.id == *id || (t.parent.is_some() && t.parent == task.parent);
    let found = all.tasks.iter().filter(is_beside);
    found.map(|t| t.id.clone()).collect()
}

/// What a store reads for a task's place: what [`PlanFacts`] lists for `place_of`, and no more.
fn as_placed(all: &PlanFacts, id: &TaskId) -> PlanFacts {
    let read = with_above(all, beside(all, id));
    let tasks = all.tasks.iter().filter(|t| read.contains(&t.id));
    PlanFacts {
        tasks: tasks.cloned().collect(),
        links: Vec::new(),
        ..all.clone()
    }
}

/// What a store reads to show a plan, or what is `under` a task of it: what [`PlanFacts`] lists
/// for `roadmap`, and no more.
fn as_shown(all: &PlanFacts, under: Option<&TaskId>) -> PlanFacts {
    let find = |id: &TaskId| all.tasks.iter().find(|t| t.id == *id).unwrap();
    let is_open = |t: &&PlanTask| t.outcome.is_none();
    let within = |tops: BTreeSet<TaskId>| {
        let mut found = tops;
        loop {
            let known = found.len();
            let is_under = |t: &&PlanTask| t.parent.as_ref().is_some_and(|p| found.contains(p));
            let under: Vec<TaskId> = all
                .tasks
                .iter()
                .filter(is_under)
                .map(|t| t.id.clone())
                .collect();
            found.extend(under);
            if found.len() == known {
                return found;
            }
        }
    };
    let placed = within(all.root.iter().cloned().collect());
    let open: BTreeSet<TaskId> = all
        .tasks
        .iter()
        .filter(is_open)
        .map(|t| t.id.clone())
        .collect();
    let epics = open.iter().filter(|id| find(id).kind == TaskKind::Epic);
    let mut read = within(epics.cloned().collect());
    read.extend(placed.iter().chain(&open).cloned());
    if let Some(id) = under {
        read.extend(within(BTreeSet::from([id.clone()])));
        read.extend(beside(all, id));
    }
    let mut read = with_above(all, read);
    loop {
        let known = read.len();
        let serves = |t: &&PlanTask| t.serves.as_ref().is_some_and(|of| read.contains(of));
        let serving: Vec<TaskId> = all
            .tasks
            .iter()
            .filter(serves)
            .map(|t| t.id.clone())
            .collect();
        read.extend(serving);
        if read.len() == known {
            break;
        }
    }
    let is_outside = |id: &TaskId| open.contains(id) && !placed.contains(id);
    let says_where = |l: &Link| is_outside(l.from()) || is_outside(l.to());
    let is_read =
        |l: &&Link| (l.kind() == LinkKind::Blocks && open.contains(l.to())) || says_where(l);
    let ends = all.links.iter().filter(|l| says_where(l));
    let ends = ends.flat_map(|l| [l.from().clone(), l.to().clone()]);
    read.extend(with_above(all, ends.collect()));
    let tasks = all.tasks.iter().filter(|t| read.contains(&t.id));
    PlanFacts {
        tasks: tasks.cloned().collect(),
        links: all.links.iter().filter(is_read).cloned().collect(),
        ..all.clone()
    }
}

/// [`PlanFacts`] lists everything a plan is shown from: with only that read, every view of it and
/// every task's place are as they are with every task and link there is.
#[test]
fn what_the_facts_list_is_enough_to_show() {
    let mut rng = Rng(0x7368_6f77_6661_6374);
    let mut left_out = 0;
    for _ in 0..1000 {
        let mut facts = rng.board();
        for n in 1..facts.tasks.len() {
            let above = facts.tasks[rng.below(n)].id.clone();
            let task = &mut facts.tasks[n];
            match rng.below(6) {
                0 | 1 => task.parent = None,
                2 => task.parent = Some(above.clone()),
                3 if task.kind != TaskKind::Epic => {
                    task.parent = None;
                    task.serves = Some(above.clone());
                }
                _ => {}
            }
            if rng.chance(40) {
                (task.holder, task.run) = (None, None);
                close(task, Outcome::Done);
            }
            let kinds = [LinkKind::RelatesTo, LinkKind::Duplicates, LinkKind::Blocks];
            let link = Link::new(kinds[rng.below(3)], above, task.id.clone()).unwrap();
            if !facts.links.contains(&link) {
                facts.links.push(link);
            }
        }
        if rng.chance(10) {
            facts.root = None;
        }
        let read = as_shown(&facts, None);
        left_out += facts.tasks.len() - read.tasks.len();
        let mut views = vec![PlanView::Summary];
        for closed in [false, true] {
            views.push(PlanView::Plan {
                under: None,
                closed,
            });
            let under = Some(rng.pick(&facts));
            views.push(PlanView::Plan { under, closed });
        }
        for view in views {
            let under = match &view {
                PlanView::Plan { under, .. } => under.as_ref(),
                PlanView::Summary => None,
            };
            let shown = roadmap(&as_shown(&facts, under), &view, now());
            assert_eq!(shown, roadmap(&facts, &view, now()), "{view:?}");
        }
        assert_eq!(plan_order(&read, now()), plan_order(&facts, now()));
        for id in facts.tasks.iter().map(|t| &t.id) {
            let read = as_placed(&facts, id);
            assert_eq!(place_of(&read, id), place_of(&facts, id));
        }
    }
    assert!(left_out >= 500, "{left_out}");
}

#[test]
fn open_work_far_under_a_task_that_moves_is_among_the_facts() {
    let mut b = Board::new();
    b.phase(2);
    b.task(3, Some(2));
    close(b.task(4, None), Outcome::Done);
    close(b.task(5, Some(4)), Outcome::Done);
    b.task(6, Some(5));
    let request = request(vec![
        place(4, Destination::Under(id(2))),
        place(3, Destination::Out),
        replace(&[2], &[3]),
    ]);
    let read = as_listed(&b.0, &request);
    let refused = decide_roadmap(&read, &id(900), &request, None, now());
    assert_eq!(refused, Err(RoadmapError::HasOpenTasks(id(2))));
}

/// [`PlanFacts`] lists everything a decision depends on: with only that read, each request is
/// decided as it is with every task and link there is.
#[test]
fn what_the_facts_list_is_enough_to_decide() {
    let mut rng = Rng(0x7265_6164_6661_6374);
    let mut taken = 0;
    for _ in 0..1000 {
        let mut facts = rng.board();
        // Deeper, with more closed and more links, for a request to reach further. `link` allows a
        // parent that isn't an epic.
        for n in 1..facts.tasks.len() {
            let above = facts.tasks[rng.below(n)].id.clone();
            let task = &mut facts.tasks[n];
            (task.holder, task.run) = (None, None);
            match rng.below(4) {
                0 => task.parent = None,
                1 => {}
                _ => task.parent = Some(above.clone()),
            }
            if rng.chance(50) {
                close(task, Outcome::Done);
            }
            if above != id(1) && rng.chance(60) {
                let link = Link::new(LinkKind::Blocks, above, task.id.clone()).unwrap();
                if !facts.links.contains(&link) {
                    facts.links.push(link);
                }
            }
        }
        let mut next = 25;
        for _ in 0..12 {
            let mut changes = Vec::new();
            if rng.chance(50) {
                changes.push(rng.change(&facts));
            }
            if changes.is_empty() || rng.chance(70) {
                let old = rng.pick(&facts);
                if rng.chance(50) {
                    changes.push(RoadmapChange::Place {
                        task: rng.pick(&facts),
                        to: Destination::Under(old.clone()),
                    });
                }
                changes.push(RoadmapChange::Replace {
                    old: vec![old],
                    with: rng.some(&facts, 2),
                });
            }
            let request = request(changes);
            let decide = |facts| decide_roadmap(facts, &id(next), &request, None, now());
            let decision = decide(&facts);
            assert_eq!(
                decide(&as_listed(&facts, &request)),
                decision,
                "{request:?}"
            );
            if let Ok(decision) = decision {
                taken += 1;
                next += u32::from(decision.root.as_ref().is_some_and(|root| root.created));
                apply(&mut facts, &decision);
            }
        }
    }
    assert!(taken >= 500, "{taken}");
}
