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
