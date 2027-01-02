//! What a roadmap needs of SurrealDB beside the core's rules and `MemStore`'s answers
//! (`roadmap_matches_mem.rs`): runs, the size of a commit, how much a plan is read from, and how
//! long that takes at N4's scale. Against a real `surreal start` (4.0.1), as `musterd`.

#[path = "support/runs.rs"]
mod runs;
#[path = "support/runtime.rs"]
mod runtime;

use core::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use jiff::Timestamp;
use muster_core::{
    Adopt, Destination, DisplayStatus, DriftKind, ExitCode, Link, LinkKind, Outcome, PlanReason,
    PlanTime, PlanView, Roadmap, RoadmapChange, RoadmapError, RoadmapRequest, RootEpic, RunEnd,
    Status, TaskId, TaskKind, Title, Versionstamp,
};
use muster_store::telemetry::{StoreEvent, with_observer};
use muster_store::{
    ConnectOptions, FeedPaging, Missing, NewTask, ProcedureStart, RoadmapChanged, RoadmapQuery,
    RoadmapWrite, ShowRequest, Store, StoreError, StoreResult, SurrealStore, Written,
};
use muster_testkit::surreal::{ScratchServer, Storage};
use runs::*;
use runtime::run;
use serde_json::json;

fn id(n: u32) -> TaskId {
    format!("uwb-{n}").parse().unwrap()
}

fn write(changes: Vec<RoadmapChange>, dry_run: bool) -> RoadmapWrite {
    RoadmapWrite {
        project: "uwb".parse().unwrap(),
        request: RoadmapRequest {
            reason: PlanReason::new("the plan changed").unwrap(),
            changes,
        },
        dry_run,
        launcher: None,
    }
}

async fn change(
    store: &SurrealStore,
    changes: Vec<RoadmapChange>,
) -> StoreResult<Written<RoadmapChanged>> {
    let write = write(changes, false);
    store.change_roadmap(&at(ORCH), &write, &response).await
}

fn root(epic: &TaskId, adopt: &[&TaskId]) -> RoadmapChange {
    RoadmapChange::Root {
        epic: RootEpic::Existing(epic.clone()),
        adopt: Adopt::These(adopt.iter().copied().cloned().collect()),
    }
}

fn under(task: &TaskId, epic: &TaskId) -> RoadmapChange {
    RoadmapChange::Place {
        task: task.clone(),
        to: Destination::Under(epic.clone()),
    }
}

fn replace(old: &[&TaskId], with: &[&TaskId]) -> RoadmapChange {
    let all = |ids: &[&TaskId]| ids.iter().copied().cloned().collect();
    RoadmapChange::Replace {
        old: all(old),
        with: all(with),
    }
}

async fn epic(store: &SurrealStore, title: &str) -> TaskId {
    let epic = NewTask {
        kind: TaskKind::Epic,
        ..new_task(title)
    };
    let made = store.create_task(&at(ORCH), epic, &response).await;
    fresh(made.unwrap()).id
}

async fn read(store: &SurrealStore) -> Roadmap {
    let query = RoadmapQuery {
        project: "uwb".parse().unwrap(),
        view: PlanView::Plan {
            under: None,
            closed: true,
        },
        time: PlanTime::Now,
    };
    store.roadmap(&query, t0()).await.unwrap()
}

/// A plan shows each live run's step, an audit holds the task it is of, and it has no place of
/// its own.
#[test]
fn a_plan_shows_the_runs_and_counts_an_audit_where_its_task_is() {
    run(|| async {
        let Some((_server, store)) = setup_on(Storage::Memory).await else {
            return;
        };
        let (top, phase) = (epic(&store, "UWB").await, epic(&store, "Phase 1").await);
        let (task, _, audit) = at_audit(&store, "audited").await;
        let building = following(&store, "to build").await;
        let changes = vec![
            root(&top, &[&phase]),
            under(&task, &phase),
            under(&building, &phase),
        ];
        let _ = fresh(change(&store, changes).await.unwrap());
        // The worker lets go, and the auditor takes the audit: that holds the task.
        let held = store.task(&task).await.unwrap();
        let token = &held.claim().unwrap().token;
        let _ = store
            .release(&at(WORKER), &task, token, None, &response)
            .await
            .unwrap();
        let _ = claim(&store, AUDITOR, &audit).await;

        let plan = read(&store).await;
        let ids: Vec<&TaskId> = plan.nodes.iter().map(|n| &n.id).collect();
        assert_eq!(ids, [&phase, &task, &building]);
        assert_eq!(plan.unplaced, []);
        let progress = plan.nodes[0].progress.unwrap();
        assert_eq!((progress.open, progress.held), (2, 1));
        assert_eq!(plan.in_flight, 1);
        let run_of = |n: usize| plan.nodes[n].run.as_ref().unwrap();
        assert_eq!((run_of(1).step.as_str(), run_of(1).round), ("audit", 1));
        // It waits for its audit, so only the other is ready.
        assert_eq!(plan.nodes[1].display, DisplayStatus::Waiting);
        assert_eq!(plan.nodes[2].display, DisplayStatus::Ready);
        assert_eq!(plan.next.len(), 1);

        let shown = store.show(&audit, &ShowRequest::WHOLE).await.unwrap();
        assert_eq!(shown.place, None);
        let shown = store.show(&task, &ShowRequest::WHOLE).await.unwrap();
        let place = shown.place.unwrap();
        assert_eq!((place.position.at, place.position.of), (1, 2));
        assert_eq!(place.path[0].id, phase);
        assert_eq!(place.gate, ["every task under this phase is closed"]);
        assert_eq!(place.after.unwrap().task.id, building);
    });
}

/// A run at its first step ends as abandoned when its task is replaced, and the task that the step
/// spawned closes with it; a run past it stops the replace.
#[test]
fn replacing_a_task_ends_a_run_that_hasnt_started_and_refuses_one_that_has() {
    run(|| async {
        let Some((server, store)) = setup_on(Storage::Memory).await else {
            return;
        };
        let (task, _, _) = at_audit(&store, "audited").await;
        let new = create(&store, "new").await;
        let held = store.task(&task).await.unwrap();
        let token = &held.claim().unwrap().token;
        let _ = store
            .release(&at(WORKER), &task, token, None, &response)
            .await
            .unwrap();
        let refused = change(&store, vec![replace(&[&task], &[&new])]).await;
        assert!(
            matches!(&refused, Err(StoreError::Roadmap(RoadmapError::RunUnderWay { step, .. }))
                if step == "audit"),
            "{refused:?}"
        );

        define(
            &store,
            &json!({"name": "look", "step": [
                {"name": "look", "kind": "task",
                 "task": {"title": "Look at {title}", "labels": [], "body": "Look at {id}."}}
            ]}),
        )
        .await;
        let old = create(&store, "looked at").await;
        let start = ProcedureStart {
            name: "look".to_owned(),
            evidence: evidence(json!({})),
        };
        let by = at(ORCH);
        let started = store.start_procedure(&by, &old, &start, &response).await;
        let spawned = run_of(&fresh(started.unwrap())).awaits.clone();
        let spawned = spawned.unwrap();
        let own = change(&store, vec![replace(&[&old], &[&spawned])]).await;
        assert!(
            matches!(&own, Err(StoreError::Roadmap(RoadmapError::MadeByARun(id))) if *id == spawned),
            "{own:?}"
        );
        let waiting = create(&store, "after").await;
        let blocks = Link::new(LinkKind::Blocks, old.clone(), waiting.clone()).unwrap();
        let _ = store.link(&at(ORCH), blocks, &response).await.unwrap();
        let before = store.task(&waiting).await.unwrap().rev.get();

        let _ = fresh(
            change(&store, vec![replace(&[&old], &[&new])])
                .await
                .unwrap(),
        );
        let closed = store.task(&old).await.unwrap();
        assert_eq!(run_of(&closed).ended, Some(RunEnd::Abandoned));
        let closure = closed.state().closure().unwrap();
        assert_eq!(closure.outcome, Outcome::Superseded);
        assert_eq!(closure.report.as_deref(), Some("the plan changed"));
        let told = events(&server, &old).await;
        let last: Vec<&str> = verbs(&told).split_off(told.len() - 4);
        assert_eq!(
            last,
            ["linked", "procedure_ended", "closed", "note_added"],
            "{told:?}"
        );
        // One commit, so one revision, with a place for each.
        let places = told[told.len() - 4..].iter();
        let places: Vec<_> = places.map(|e| (&e["task_rev"], &e["task_seq"])).collect();
        let rev = json!(closed.rev);
        for (seq, place) in places.into_iter().enumerate() {
            assert_eq!(place, (&rev, &json!(seq)));
        }
        let spawned = store.task(&spawned).await.unwrap();
        assert_eq!(spawned.status(), Status::Closed);
        // What waited is written once, though it is an end of two links and a dependant.
        assert_eq!(store.task(&waiting).await.unwrap().rev.get(), before + 1);
    });
}

/// The metrics that `muster doctor` judges hear of both operations, by name.
#[test]
fn both_operations_are_timed() {
    run(|| async {
        let Some((_server, store)) = setup_on(Storage::Memory).await else {
            return;
        };
        let top = epic(&store, "UWB").await;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let heard = Arc::clone(&calls);
        let observer = Arc::new(move |event: StoreEvent| {
            if let StoreEvent::Call { operation, .. } = event {
                heard.lock().unwrap().push(operation);
            }
        });
        let work = async {
            let _ = fresh(change(&store, vec![root(&top, &[])]).await.unwrap());
            read(&store).await
        };
        let plan = Box::pin(with_observer(observer, work)).await;
        assert_eq!(plan.root.unwrap().id, top);
        assert_eq!(*calls.lock().unwrap(), ["change_roadmap", "roadmap"]);
    });
}

/// `count` tasks from number `first`, each with a body of `body` bytes, `fields` beside it.
fn seed(first: u32, count: u32, body: usize, fields: &str) -> String {
    let last = first + count;
    // `string::repeat` gives at most a mebibyte.
    format!(
        "INSERT INTO task array::map(array::range({first}, {last}), |$n| {{ \
         id: type::record('task', ['uwb', $n]), project: project:uwb, \
         title: 'A task of ordinary length, number ' + <string> $n, \
         body: string::repeat('x', {body}), {fields} }}) RETURN NONE;"
    )
}

/// Puts the tasks from `first` under `parent`, an expression of the task's number `$n`.
fn seed_under(first: u32, count: u32, parent: &str) -> String {
    format!(
        "INSERT RELATION INTO parent_of array::map(array::range({first}, {}), |$n| {{ \
         in: type::record('task', ['uwb', {parent}]), \
         out: type::record('task', ['uwb', $n]) }}) RETURN NONE;",
        first + count
    )
}

async fn seeded(server: &ScratchServer, statements: &[String]) {
    for sql in statements {
        server.sql(sql).await.unwrap();
    }
    server
        .sql("UPDATE project:uwb SET next_number = 100000;")
        .await
        .unwrap();
}

/// A change whose tasks don't fit one commit is refused, dry run or not, before it writes any of
/// them; each half of it is made.
#[test]
fn a_change_too_large_for_one_commit_is_refused_and_writes_nothing() {
    run(|| async {
        let Some((server, store)) = setup_on(Storage::Memory).await else {
            return;
        };
        let statements = [
            seed(1, 2, 1, "kind: 'epic'"),
            seed(3, 6, 100_000, "kind: 'task'"),
        ];
        seeded(&server, &statements).await;
        // A quarter of a reply's limit is what a commit may hold: here 500,000 bytes.
        let options = ConnectOptions {
            max_reply: 2_000_000,
            ..as_user(&server, server.musterd().unwrap())
        };
        let small = SurrealStore::open(options).await.unwrap();
        let all: Vec<RoadmapChange> = (3..9).map(|n| under(&id(n), &id(1))).collect();
        for dry_run in [true, false] {
            let write = write(all.clone(), dry_run);
            let refused = small.change_roadmap(&at(ORCH), &write, &response).await;
            let refused = refused.unwrap_err();
            assert_eq!(refused.exit_code(), ExitCode::BadInput);
            let too_large = RoadmapError::TooLarge { most: 500_000 };
            assert!(
                matches!(&refused, StoreError::Roadmap(e) if *e == too_large),
                "{refused:?}"
            );
        }
        for n in 1..9 {
            assert_eq!(store.task(&id(n)).await.unwrap().rev.get(), 1, "{n}");
        }
        for half in all.chunks(3) {
            let _ = fresh(change(&small, half.to_vec()).await.unwrap());
        }
        assert_eq!(store.task(&id(8)).await.unwrap().rev.get(), 2);
    });
}

/// A change that names a task that doesn't exist says so, whatever else it names.
#[test]
fn a_change_that_names_no_task_is_refused_as_that() {
    run(|| async {
        let Some((_server, store)) = setup_on(Storage::Memory).await else {
            return;
        };
        let (top, phase) = (epic(&store, "UWB").await, epic(&store, "Phase 1").await);
        let _ = fresh(change(&store, vec![root(&top, &[&phase])]).await.unwrap());
        let gone = id(999);
        for changes in [
            vec![under(&phase, &gone)],
            vec![under(&gone, &phase)],
            vec![replace(&[&phase], &[&gone])],
            vec![replace(&[&gone], &[&phase])],
        ] {
            let refused = change(&store, changes).await;
            assert!(
                matches!(&refused, Err(StoreError::NotFound(Missing::Task(t))) if *t == gone),
                "{refused:?}"
            );
        }
    });
}

/// An epic with 499 tasks that have no rank, and one more outside it, each with a body of `body`
/// bytes. Returns how many bytes the tasks come to.
async fn five_hundred_tasks(server: &ScratchServer, body: usize) -> u64 {
    let mut statements = vec![seed(1, 1, 1, "kind: 'epic'")];
    for first in [100, 200, 300, 400, 500] {
        statements.push(seed(first, 100, body, "kind: 'task'"));
    }
    statements.push(seed_under(100, 499, "1"));
    seeded(server, &statements).await;
    let sizes = "RETURN math::sum((SELECT VALUE bytes::len(encoding::cbor::encode($this)) \
                 FROM task));";
    server.sql(sizes).await.unwrap()[0].as_u64().unwrap()
}

/// Writes all of [`five_hundred_tasks`]: the one outside goes last, so all before it get a rank.
/// 99 of them then replace 99 others, so 198 are written for a link too, and half of those are
/// closed.
fn change_all_five_hundred() -> Vec<RoadmapChange> {
    let mut changes = vec![under(&id(599), &id(1))];
    changes.extend((100..199).map(|n| replace(&[&id(n)], &[&id(n + 100)])));
    changes
}

/// The largest change there can be, 500 tasks that come to just under the 16 MiB a commit may
/// hold, is one the feed can be read past: a task is in its change set once, whatever was done to
/// it. How long the change takes is printed, against the 2 seconds a call has.
#[test]
fn the_largest_change_reads_back_from_the_feed() {
    run(|| async {
        let Some((server, store)) = setup_on(Storage::SurrealKv).await else {
            return;
        };
        let held = five_hundred_tasks(&server, 32_768).await;
        assert!((15 << 20..16 << 20).contains(&held), "{held}");
        let paging = FeedPaging::new();
        let some = NonZeroU32::new(1000).unwrap();
        let seeds = store.changes_since_paged(Versionstamp::ZERO, some, &paging);
        let seeds = seeds.await.unwrap();
        let last = seeds.last().map_or(Versionstamp::ZERO, |c| c.versionstamp);

        let begun = Instant::now();
        let changed = change(&store, change_all_five_hundred()).await;
        let decided = fresh(changed.unwrap()).decision;
        let took = begun.elapsed();
        eprintln!("the largest change, {held} bytes in 500 tasks, took {took:?}");
        assert_eq!((decided.placed.len(), decided.closed.len()), (500, 99));
        assert_eq!(decided.links.len(), 99);

        // Room for the tasks once and the events, and not for one task in ten twice.
        let reader = SurrealStore::open(ConnectOptions {
            max_reply: 17 << 20,
            ..as_user(&server, server.musterd().unwrap())
        });
        let paging = FeedPaging::new();
        let reader = reader.await.unwrap();
        let read = reader.changes_since_paged(last, some, &paging);
        let read = read.await.unwrap();
        let newest = read.last().unwrap();
        assert!(newest.versionstamp > last);
        // A place for each, a close and its report's note, and two ends of each link.
        assert_eq!(newest.entries.len(), 500 + 2 * 99 + 2 * 99);
    });
}

/// A plan of more open tasks than one is read from says so, and an epic whose tasks were left out
/// is never said to be done.
#[test]
fn a_plan_too_large_to_read_whole_says_so() {
    run(|| async {
        let Some((server, store)) = setup_on(Storage::Memory).await else {
            return;
        };
        let statements = [
            seed(1, 3, 1, "kind: 'epic', acceptance: ['holds']"),
            seed(10, 2100, 1, "kind: 'task'"),
            seed_under(2, 2, "1"),
            seed_under(10, 2100, "2"),
            "UPDATE project:uwb SET roadmap = task:['uwb', 1];".to_owned(),
        ];
        seeded(&server, &statements).await;
        let plan = read(&store).await;
        assert!(plan.truncated);
        let progress = plan.nodes[0].progress.unwrap();
        assert!(progress.cut && progress.open > 2000, "{progress:?}");
        assert_eq!(plan.nodes.last().unwrap().id, id(3));
        let kinds: Vec<_> = plan.drift_counts.keys().collect();
        assert_eq!(kinds, [&DriftKind::Empty]);
        // One of its tasks still has its place, among all of them.
        let shown = store.show(&id(2109), &ShowRequest::WHOLE).await.unwrap();
        let place = shown.place.unwrap();
        assert_eq!((place.position.at, place.position.of), (2100, 2100));
    });
}

/// A gate too long to list is said to be, and the phase that has it still has one.
#[test]
fn a_gate_too_long_to_list_is_still_a_gate() {
    run(|| async {
        let Some((server, store)) = setup_on(Storage::Memory).await else {
            return;
        };
        // A function gives at most a mebibyte, so not `array::repeat`.
        let one = "string::repeat('g', 1000000)";
        let long = format!("acceptance: [{one}, {one}, {one}], kind: 'epic'");
        let statements = [
            seed(1, 1, 1, "kind: 'epic'"),
            seed(2, 2, 1, &long),
            seed_under(2, 2, "1"),
            "UPDATE project:uwb SET roadmap = task:['uwb', 1];".to_owned(),
        ];
        seeded(&server, &statements).await;
        let plan = read(&store).await;
        assert!(plan.truncated);
        assert_eq!(plan.gates, 2);
        assert_eq!(plan.nodes[0].gate.len(), 3);
        let instead = "the criteria are too long to list: see uwb-3 itself";
        assert_eq!(plan.nodes[1].gate, [instead]);
    });
}

/// The same plan on a date and since one, when every task has changed since, with three events each.
async fn measure_dates(server: &ScratchServer, store: &SurrealStore) {
    let date = Timestamp::now();
    let mut events = Vec::new();
    for first in (0..10).map(|n| 1 + 1000 * n) {
        events.push(format!(
            "INSERT INTO event array::flatten(array::map(array::range({first}, {}), |$n| \
             array::map([101, 102, 103], |$rev| {{ \
             task: type::record('task', ['uwb', $n]), task_rev: $rev, task_seq: 0, \
             actor: 'mac:a', machine: 'mac', verb: 'edited', at: time::now(), \
             before: {{ title: 'Before' }}, after: {{ title: 'After' }} }}))) RETURN NONE;",
            first + 1000
        ));
    }
    seeded(server, &events).await;
    for time in [PlanTime::At(date), PlanTime::Since(date)] {
        let query = RoadmapQuery {
            project: "uwb".parse().unwrap(),
            view: PlanView::Plan {
                under: None,
                closed: false,
            },
            time,
        };
        for _ in 0..3 {
            let begun = Instant::now();
            let plan = store.roadmap(&query, Timestamp::now()).await;
            let took = begun.elapsed();
            let plan = plan.map(|plan| (plan.nodes.len(), plan.open, plan.truncated));
            eprintln!("{time:?}: {took:?}, nodes, open and cut: {plan:?}");
        }
    }
}

/// How long a plan, as it is and on a date, a task's place and a new root that adopts every epic
/// take in a project of
/// N4's: 10,000 tasks of which 500 are open, a third of the closed ones audits, all but those
/// under 46 epics. A measurement, not a check: run it by hand, once.
#[test]
#[ignore = "a measurement at N4's scale, run by hand"]
fn measure_a_plan_at_n4s_scale() {
    run(|| async {
        let Some((server, store)) = setup_on(Storage::SurrealKv).await else {
            return;
        };
        let closed = "kind: 'task', status: 'closed', outcome: 'done', acceptance: ['a', 'b'], \
             serves: IF $n % 3 = 0 { { task: type::record('task', ['uwb', $n - 1]), \
             step: 'audit', round: 1 } } ELSE { NONE }";
        let mut statements = vec![
            seed(1, 46, 600, "kind: 'epic', acceptance: ['holds']"),
            seed_under(2, 5, "1"),
            seed_under(7, 40, "2 + $n % 5"),
        ];
        for first in (0..9).map(|n| 100 + 1000 * n) {
            statements.push(seed(first, 1000, 600, closed));
        }
        statements.push(seed(9100, 400, 600, closed));
        statements.push(seed(9500, 500, 600, "kind: 'task', acceptance: ['a']"));
        // The open tasks and the closed ones that serve nothing, under the inner epics.
        statements.push(
            "INSERT RELATION INTO parent_of array::map(array::filter(array::range(100, 10000), \
             |$n| $n % 3 != 0 OR $n >= 9500), |$n| { \
             in: type::record('task', ['uwb', 7 + $n % 40]), \
             out: type::record('task', ['uwb', $n]) }) RETURN NONE;"
                .to_owned(),
        );
        statements.push(
            "INSERT RELATION INTO blocks array::map(array::range(9501, 9700), |$n| { \
             in: type::record('task', ['uwb', $n - 1]), \
             out: type::record('task', ['uwb', $n]) }) RETURN NONE;"
                .to_owned(),
        );
        seeded(&server, &statements).await;
        let now = Timestamp::now();
        let begun = Instant::now();
        let title = Title::new("Everything").unwrap();
        let init = RoadmapChange::Root {
            epic: RootEpic::New(title),
            adopt: Adopt::All,
        };
        let _ = fresh(change(&store, vec![init]).await.unwrap());
        eprintln!("a new root that adopts every epic: {:?}", begun.elapsed());
        for view in [
            PlanView::Summary,
            PlanView::Plan {
                under: None,
                closed: false,
            },
            PlanView::Plan {
                under: None,
                closed: true,
            },
        ] {
            let query = RoadmapQuery {
                project: "uwb".parse().unwrap(),
                view,
                time: PlanTime::Now,
            };
            for _ in 0..3 {
                let begun = Instant::now();
                let plan = store.roadmap(&query, now).await.unwrap();
                let took = begun.elapsed();
                let nodes = plan.nodes.len();
                eprintln!("{took:?}, {nodes} nodes, cut: {}", plan.truncated);
                assert_eq!(plan.open, 500);
            }
        }
        measure_dates(&server, &store).await;
        let plain = ShowRequest {
            notes: None,
            events: None,
            ..ShowRequest::WHOLE
        };
        for task in [id(9600), id(9601)] {
            let begun = Instant::now();
            let shown = store.show(&task, &plain).await.unwrap();
            let took = begun.elapsed();
            eprintln!("show: {took:?}, {:?}", shown.place.unwrap().position);
        }
        let begun = Instant::now();
        let changes = vec![under(&id(9600), &id(8))];
        let _ = fresh(change(&store, changes).await.unwrap());
        eprintln!("one move: {:?}", begun.elapsed());
    });
}

/// How long a change of 500 tasks takes, by how large the tasks are: the largest there can be, and
/// one as wide of tasks with short texts. A measurement, not a check: run it by hand, once.
#[test]
#[ignore = "a measurement, run by hand"]
fn measure_a_change_of_500_tasks_by_their_size() {
    run(|| async {
        for body in [600, 16_384, 32_768] {
            for _ in 0..3 {
                let Some((server, store)) = setup_on(Storage::SurrealKv).await else {
                    return;
                };
                let held = five_hundred_tasks(&server, body).await;
                let write = write(change_all_five_hundred(), true);
                let begun = Instant::now();
                let dry = store.change_roadmap(&at(ORCH), &write, &response).await;
                let decided = begun.elapsed();
                let _ = dry.unwrap();
                let begun = Instant::now();
                let made = change(&store, change_all_five_hundred()).await;
                let took = begun.elapsed();
                let failed = made.err();
                eprintln!("{held} bytes: dry run {decided:?}, change {took:?}, error: {failed:?}");
            }
        }
    });
}

/// How long `show` takes for a task among 10,000 siblings, with 500 of them open and with all. A
/// measurement, not a check: run it by hand, once.
#[test]
#[ignore = "a measurement, run by hand"]
fn measure_show_among_very_many_siblings() {
    run(|| async {
        for open in [500, 10_000] {
            let Some((server, store)) = setup_on(Storage::SurrealKv).await else {
                return;
            };
            let mut statements = vec![
                seed(1, 2, 600, "kind: 'epic', acceptance: ['holds']"),
                seed_under(2, 1, "1"),
            ];
            for first in (0..20).map(|n| 100 + 500 * n) {
                let fields = if first < 100 + open {
                    "kind: 'task'"
                } else {
                    "kind: 'task', status: 'closed', outcome: 'done'"
                };
                statements.push(seed(first, 500, 600, fields));
                statements.push(seed_under(first, 500, "2"));
            }
            statements.push("UPDATE project:uwb SET roadmap = task:['uwb', 1];".to_owned());
            seeded(&server, &statements).await;
            for task in [id(100), id(350), id(599)] {
                let begun = Instant::now();
                let shown = store.show(&task, &ShowRequest::WHOLE).await;
                let took = begun.elapsed();
                let place = shown.unwrap().place.map(|place| place.position);
                eprintln!("{open} open of 10,000 siblings: {took:?}, {place:?}");
            }
        }
    });
}
