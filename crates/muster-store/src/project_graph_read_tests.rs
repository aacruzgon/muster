//! The reads of a project's graph at limits small enough to reach.

use super::*;
use crate::surreal::tests::{mem_store, raw};
use crate::test_runtime::run;
use crate::{Direction, ProjectGraphReads};

/// Of a task's links past the limit, the first by id are kept, whatever order the database
/// gives them in, and each is among the open or the closed by its other end's status: a blocked
/// task is open work too.
#[test]
fn neighbours_are_the_first_links_by_id_told_apart_by_the_other_ends_status() {
    run(|| async {
        let store = mem_store().await;
        // `uwb-1` is blocked by, and `uwb-2` blocks, `web-1` to `web-24`: the first twelve
        // closed, the next six blocked and the rest open.
        raw(&store)
            .run_text(
                "CREATE project:uwb SET name = 'uwb', next_number = 3;
                 CREATE project:web SET name = 'web', next_number = 25;
                 FOR $n IN 1..3 {
                    CREATE type::record('task', ['uwb', $n]) SET project = project:uwb,
                        title = 'hub';
                 };
                 FOR $i IN 0..24 {
                    LET $n = ($i * 7) % 24 + 1;
                    LET $task = type::record('task', ['web', $n]);
                    CREATE $task SET project = project:web, title = 'near',
                        status = IF $n <= 12 { 'closed' } ELSE IF $n <= 18 { 'blocked' }
                            ELSE { 'open' },
                        outcome = IF $n <= 12 { 'done' } ELSE { NONE },
                        blocked = IF $n > 12 AND $n <= 18 { { reason: 'a part',
                            on: 'external', since: d'2026-12-01T00:00:00Z' } } ELSE { NONE };
                    RELATE $task->blocks->(type::record('task', ['uwb', 1]));
                    RELATE (type::record('task', ['uwb', 2]))->blocks->$task;
                 };",
            )
            .await
            .unwrap();
        let project: ProjectKey = "uwb".parse().unwrap();
        for (hub, direction) in [
            ("uwb-1", Direction::Arriving),
            ("uwb-2", Direction::Leaving),
        ] {
            let (hub, project) = (&BTreeSet::from([hub.parse().unwrap()]), &project);
            let (open, closed) = store
                .read(|tx| async move {
                    let reads = ProjectReads {
                        tx: &tx,
                        project,
                        now: Timestamp::UNIX_EPOCH,
                        links_until: Instant::now(),
                        tasks_until: Instant::now(),
                    };
                    let open = reads.open_neighbours(hub, direction, 8).await;
                    let closed = reads.closed_neighbours(hub, direction, 8).await;
                    let found = open.and_then(|open| Ok((open, closed?)));
                    (tx, found)
                })
                .await
                .unwrap();
            let other = |link: &Link| match direction {
                Direction::Arriving => link.from().number.get(),
                Direction::Leaving => link.to().number.get(),
            };
            let open: Vec<u32> = open.iter().map(other).collect();
            let closed: Vec<u32> = closed.iter().map(|(link, _)| other(link)).collect();
            assert_eq!(open, Vec::from_iter(13..=20), "{direction:?}");
            assert_eq!(closed, Vec::from_iter(1..=8), "{direction:?}");
        }
    });
}

/// The links come a task's at a time, whichever end it is, so what a cut read has is every link
/// of all its tasks but the last.
#[test]
fn neighbours_come_one_tasks_after_anothers() {
    run(|| async {
        let store = mem_store().await;
        // `web-1` to `web-4`, two of them closed, each block `uwb-1` and `uwb-2`.
        raw(&store)
            .run_text(
                "CREATE project:uwb SET name = 'uwb', next_number = 3;
                 CREATE project:web SET name = 'web', next_number = 5;
                 FOR $n IN 1..3 {
                    CREATE type::record('task', ['uwb', $n]) SET project = project:uwb,
                        title = 'blocked';
                 };
                 FOR $n IN 1..5 {
                    LET $task = type::record('task', ['web', $n]);
                    CREATE $task SET project = project:web, title = 'near',
                        status = IF $n <= 2 { 'closed' } ELSE { 'open' },
                        outcome = IF $n <= 2 { 'done' } ELSE { NONE };
                    FOR $m IN 1..3 {
                        RELATE $task->blocks->(type::record('task', ['uwb', $m]));
                    };
                 };",
            )
            .await
            .unwrap();
        let project = &"uwb".parse().unwrap();
        let blocked = &["uwb-1", "uwb-2"].map(|id| id.parse().unwrap()).into();
        let (open, closed) = store
            .read(|tx| async move {
                let reads = ProjectReads {
                    tx: &tx,
                    project,
                    now: Timestamp::UNIX_EPOCH,
                    links_until: Instant::now(),
                    tasks_until: Instant::now(),
                };
                let open = reads.open_neighbours(blocked, Direction::Arriving, 3).await;
                let closed = reads
                    .closed_neighbours(blocked, Direction::Arriving, 3)
                    .await;
                let found = open.and_then(|open| Ok((open, closed?)));
                (tx, found)
            })
            .await
            .unwrap();
        let said = |link: &Link| format!("{} {}", link.from(), link.to());
        let open: Vec<String> = open.iter().map(said).collect();
        assert_eq!(open, ["web-3 uwb-1", "web-4 uwb-1", "web-3 uwb-2"]);
        let closed: Vec<String> = closed.iter().map(|(link, _)| said(link)).collect();
        assert_eq!(closed, ["web-1 uwb-1", "web-2 uwb-1", "web-1 uwb-2"]);
    });
}

/// The same of the links that leave, whose tasks are at the other end.
#[test]
fn neighbours_that_leave_come_one_tasks_after_anothers() {
    run(|| async {
        let store = mem_store().await;
        // `uwb-1` and `uwb-2` each block `web-1` to `web-4`, two of them closed.
        raw(&store)
            .run_text(
                "CREATE project:uwb SET name = 'uwb', next_number = 3;
                 CREATE project:web SET name = 'web', next_number = 5;
                 FOR $n IN 1..5 {
                    CREATE type::record('task', ['web', $n]) SET project = project:web,
                        title = 'near', status = IF $n <= 2 { 'closed' } ELSE { 'open' },
                        outcome = IF $n <= 2 { 'done' } ELSE { NONE };
                 };
                 FOR $n IN 1..3 {
                    LET $task = type::record('task', ['uwb', $n]);
                    CREATE $task SET project = project:uwb, title = 'blocks';
                    FOR $m IN 1..5 {
                        RELATE $task->blocks->(type::record('task', ['web', $m]));
                    };
                 };",
            )
            .await
            .unwrap();
        let project = &"uwb".parse().unwrap();
        let blocking = &["uwb-1", "uwb-2"].map(|id| id.parse().unwrap()).into();
        let (open, closed) = store
            .read(|tx| async move {
                let reads = ProjectReads {
                    tx: &tx,
                    project,
                    now: Timestamp::UNIX_EPOCH,
                    links_until: Instant::now(),
                    tasks_until: Instant::now(),
                };
                let open = reads.open_neighbours(blocking, Direction::Leaving, 3).await;
                let closed = reads
                    .closed_neighbours(blocking, Direction::Leaving, 3)
                    .await;
                let found = open.and_then(|open| Ok((open, closed?)));
                (tx, found)
            })
            .await
            .unwrap();
        let said = |link: &Link| format!("{} {}", link.from(), link.to());
        let open: Vec<String> = open.iter().map(said).collect();
        assert_eq!(open, ["uwb-1 web-3", "uwb-1 web-4", "uwb-2 web-3"]);
        let closed: Vec<String> = closed.iter().map(|(link, _)| said(link)).collect();
        assert_eq!(closed, ["uwb-1 web-1", "uwb-1 web-2", "uwb-2 web-1"]);
    });
}

/// With no time for any link the frontier and its epics are answered all the same, the epics
/// without counts, and said to be cut short.
#[test]
fn a_graph_with_no_time_for_links_is_its_frontier_and_says_so() {
    run(|| async {
        let store = mem_store().await;
        raw(&store)
            .run_text(
                "CREATE project:uwb SET name = 'uwb', next_number = 4;
                 CREATE task:['uwb', 1] SET project = project:uwb, title = 'first';
                 CREATE task:['uwb', 2] SET project = project:uwb, title = 'next';
                 CREATE task:['uwb', 3] SET project = project:uwb, title = 'all', kind = 'epic';
                 RELATE task:['uwb', 1]->blocks->task:['uwb', 2];
                 RELATE task:['uwb', 3]->parent_of->task:['uwb', 1];",
            )
            .await
            .unwrap();
        let query = crate::ProjectGraphQuery {
            project: "uwb".parse().unwrap(),
            frontier: DisplayStatus::FRONTIER.into(),
            hops: 2,
        };
        let now = Timestamp::UNIX_EPOCH;
        let whole = project_graph(&store, &query, now).await.unwrap();
        assert_eq!((whole.tasks.len(), whole.truncated), (3, false));
        assert!(whole.tasks[2].subtasks.is_some());
        let query = &query;
        let graph = store
            .read(|tx| async move {
                let reads = ProjectReads {
                    tx: &tx,
                    project: &query.project,
                    now,
                    links_until: Instant::now(),
                    tasks_until: Instant::now(),
                };
                let graph = crate::project_graph(&reads, query).await;
                (tx, graph)
            })
            .await
            .unwrap();
        let held: Vec<_> = graph.tasks.iter().map(|t| t.downstream_open).collect();
        assert_eq!(held, [0, 0]);
        assert_eq!(graph.tasks[1].subtasks, None);
        assert!(graph.truncated && graph.closed_truncated);
    });
}

/// Open tasks are judged by the statuses of what blocks them, which are read while there is time.
#[test]
fn a_task_whose_blockers_there_is_no_time_to_read_is_left_out() {
    run(|| async {
        let store = mem_store().await;
        // `uwb-3` waits on `uwb-1`; what blocked `uwb-4` is closed. Nothing blocks `uwb-5`,
        // which comes last all the same.
        raw(&store)
            .run_text(
                "CREATE project:uwb SET name = 'uwb', next_number = 6;
                 FOR $n IN 1..6 {
                    CREATE type::record('task', ['uwb', $n]) SET project = project:uwb,
                        title = 'a task', priority = IF $n = 5 { 3 } ELSE { 2 },
                        status = IF $n = 2 { 'closed' } ELSE { 'open' },
                        outcome = IF $n = 2 { 'done' } ELSE { NONE };
                 };
                 RELATE task:['uwb', 1]->blocks->task:['uwb', 3];
                 RELATE task:['uwb', 2]->blocks->task:['uwb', 3];
                 RELATE task:['uwb', 2]->blocks->task:['uwb', 4];",
            )
            .await
            .unwrap();
        let project = &"uwb".parse().unwrap();
        let all = &(1..6)
            .map(|n| format!("uwb-{n}").parse().unwrap())
            .collect();
        for time in [false, true] {
            let until = Instant::now() + Duration::from_secs(if time { 60 } else { 0 });
            let (listed, named, counts) = store
                .read(|tx| async move {
                    let reads = ProjectReads {
                        tx: &tx,
                        project,
                        now: Timestamp::UNIX_EPOCH,
                        links_until: until,
                        tasks_until: until,
                    };
                    let found = async {
                        let listed = reads.open_tasks(10).await?;
                        Ok((
                            listed,
                            reads.tasks(all).await?,
                            reads.link_counts(all).await?,
                        ))
                    };
                    let found = found.await;
                    (tx, found)
                })
                .await
                .unwrap();
            assert_eq!((listed.cut, named.cut), (!time, !time));
            let said = |judged: crate::JudgedTasks| -> Vec<String> {
                let tasks = judged.tasks.iter();
                tasks
                    .map(|(task, display)| format!("{} {display}", task.id))
                    .collect()
            };
            let (listed, mut named) = (said(listed), said(named));
            named.sort();
            if time {
                let open = ["uwb-1 ready", "uwb-3 waiting", "uwb-4 ready", "uwb-5 ready"];
                assert_eq!(listed, open);
                let every = [
                    "uwb-1 ready",
                    "uwb-2 closed",
                    "uwb-3 waiting",
                    "uwb-4 ready",
                    "uwb-5 ready",
                ];
                assert_eq!(named, every);
            } else {
                assert_eq!(listed, ["uwb-1 ready", "uwb-5 ready"]);
                assert_eq!(named, ["uwb-1 ready", "uwb-2 closed", "uwb-5 ready"]);
            }
            let counts: Vec<_> = counts.values().map(|c| (c.arriving, c.leaving)).collect();
            assert_eq!(counts, [(0, 1), (0, 2), (2, 0), (1, 0), (0, 0)]);
        }
    });
}

/// An open task that more blocks than one read takes is left out unread, whatever the time; one
/// that as many block is judged.
#[test]
fn a_task_that_more_blocks_than_one_read_takes_is_left_out() {
    run(|| async {
        let store = mem_store().await;
        // What blocks `uwb-2` is one more than what blocks `uwb-1`, and all of it is closed.
        raw(&store)
            .run_text(
                "CREATE project:uwb SET name = 'uwb', next_number = 12;
                 FOR $n IN 1..=11 {
                    CREATE type::record('task', ['uwb', $n]) SET project = project:uwb,
                        title = 'a task', status = IF $n > 2 { 'closed' } ELSE { 'open' },
                        outcome = IF $n > 2 { 'done' } ELSE { NONE };
                 };
                 FOR $n IN 3..=11 {
                    LET $from = type::record('task', ['uwb', $n]);
                    IF $n < 11 { RELATE $from->blocks->task:['uwb', 1] };
                    RELATE $from->blocks->task:['uwb', 2];
                 };",
            )
            .await
            .unwrap();
        let project = &"uwb".parse().unwrap();
        let until = Instant::now() + Duration::from_secs(60);
        let listed = store
            .read(|tx| async move {
                let reads = ProjectReads {
                    tx: &tx,
                    project,
                    now: Timestamp::UNIX_EPOCH,
                    links_until: until,
                    tasks_until: until,
                };
                let listed = reads.open_tasks(10).await;
                (tx, listed)
            })
            .await
            .unwrap();
        let found: Vec<_> = listed
            .tasks
            .iter()
            .map(|(t, d)| (t.id.to_string(), *d))
            .collect();
        assert_eq!(found, [("uwb-1".to_owned(), DisplayStatus::Ready)]);
        assert!(listed.cut);
    });
}
