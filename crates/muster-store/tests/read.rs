//! The store's reads (roadmap S2) against a real `surreal start` (4.0.1), T1's
//! `ScratchServer`, provisioned as production is, with the store signed in as `musterd`: each
//! method's documented behaviour and errors, id order asked for and not left to the scan
//! (P0.1), readiness agreeing with `muster-core`'s `assess` over random graphs, and the
//! answers matching `MemStore`'s for the same data.
//!
//! Rows are written as root with SurrealQL (`support/seed.rs`): the store's own writes are
//! other tasks'. Each test skips, with a message, when there is no `surreal` binary
//! (`MUSTER_SURREAL_BIN`), unless `MUSTER_REQUIRE_SURREAL=1`, which CI sets.

#[path = "support/runtime.rs"]
mod runtime;
#[path = "support/seed.rs"]
mod seed;

use core::fmt::Write as _;
use core::num::NonZeroU32;
use std::collections::BTreeSet;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    Actor, AgentId, Blocked, BlockedOn, Claim, ClaimEnd, ClaimEpoch, ClaimToken, Closure, EventId,
    EventTask, EventVerb, ExitCode, HistoryEntry, HistoryPosition, InvariantViolation, LastClaim,
    Link, LinkKind, Note, NoteKind, Outcome, Priority, ProjectKey, Readiness, ReadinessFacts,
    Revision, Status, SystemActor, Task, TaskId, TaskKind, TaskState, Title, assess,
};
use muster_store::{
    DependencyTask, Missing, ProjectGraphQuery, ReadyQuery, SchemaVersion, ShowRequest, Store,
    StoreError, SubtaskCounts, TaskFilter,
};
use muster_testkit::surreal::Storage;
use runtime::run;
use seed::{env, env_on, note, project, put, relate};

/// A task with every field at its default: open, unclaimed, priority 2, kind `task`.
fn parts(id: &str) -> muster_core::TaskParts {
    let t: Timestamp = "2026-11-24T00:00:00Z".parse().unwrap();
    muster_core::TaskParts {
        procedure: None,
        serves: None,
        decisions: Vec::new(),
        id: id.parse().unwrap(),
        title: Title::new(format!("task {id}")).unwrap(),
        body: String::new(),
        kind: TaskKind::Task,
        priority: Priority::DEFAULT,
        state: TaskState::Open,
        labels: BTreeSet::new(),
        acceptance: Vec::new(),
        files: Vec::new(),
        last_claim: None,
        claim_epoch: ClaimEpoch::NEVER,
        defer_until: None,
        rank: None,
        rev: Revision::FIRST,
        created_by: None,
        created_at: t,
        updated_at: t,
    }
}

/// The edge as a [`Link`].
fn link(kind: LinkKind, from: &str, to: &str) -> Link {
    Link::new(kind, from.parse().unwrap(), to.parse().unwrap()).unwrap()
}

fn tid(s: &str) -> TaskId {
    s.parse().unwrap()
}

fn key(s: &str) -> ProjectKey {
    s.parse().unwrap()
}

fn now() -> Timestamp {
    "2026-11-24T12:00:00Z".parse().unwrap()
}

fn secs(n: i64) -> SignedDuration {
    SignedDuration::from_secs(n)
}

fn limit(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).unwrap()
}

fn labels(l: &[&str]) -> BTreeSet<String> {
    l.iter().map(|s| (*s).to_owned()).collect()
}

fn ready_in(project: &str, l: &[&str], n: u32) -> ReadyQuery {
    ReadyQuery {
        project: Some(key(project)),
        labels: labels(l),
        limit: limit(n),
    }
}

fn ids(tasks: &[Task]) -> Vec<String> {
    tasks.iter().map(|t| t.id.to_string()).collect()
}

fn claim(agent: &str, epoch: u32, until: Timestamp) -> Claim {
    let mut e = ClaimEpoch::NEVER;
    for _ in 0..epoch {
        e = e.next().unwrap();
    }
    Claim {
        agent: agent.parse().unwrap(),
        token: ClaimToken::from_hex("ab".repeat(32)).unwrap(),
        epoch: e,
        claimed_at: until - SignedDuration::from_mins(15),
        lease_until: until,
        lease: None,
    }
}

/// `p` as a task claimed by `agent` under a lease ending at `until`: epoch 1.
fn claimed(mut p: muster_core::TaskParts, agent: &str, until: Timestamp) -> muster_core::TaskParts {
    p.claim_epoch = ClaimEpoch::NEVER.next().unwrap();
    p.state = TaskState::InProgress(claim(agent, 1, until));
    p
}

fn closed(mut p: muster_core::TaskParts) -> muster_core::TaskParts {
    p.state = TaskState::Closed(Closure {
        outcome: Outcome::Done,
        report: Some("done".to_owned()),
    });
    p
}

fn task_of(p: muster_core::TaskParts) -> Task {
    Task::new(p).unwrap()
}

/// A place in a task's history: its `rev` after a commit, and a place in that commit.
fn place(rev: u32, seq: u16) -> HistoryPosition {
    HistoryPosition {
        task_rev: revision(rev),
        seq,
    }
}

// ---------------------------------------------------------------------------------------------
// task, tasks
// ---------------------------------------------------------------------------------------------

#[test]
fn task_returns_every_field_as_stored_and_not_found_otherwise() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "uwb").await;
        // Every state a task can be in, each with the fields it carries.
        let mut open = parts("uwb-1");
        open.body = "the brief".to_owned();
        open.kind = TaskKind::Bug;
        open.priority = Priority::URGENT;
        open.labels = labels(&["a", "b"]);
        open.acceptance = vec!["one".to_owned(), "two".to_owned()];
        open.files = vec!["crates/x.rs".to_owned()];
        open.defer_until = Some(now() + secs(60));
        open.rev = Revision::FIRST.next().unwrap();
        let mut taken = claimed(parts("uwb-2"), "mac:w1", now() + secs(900));
        taken.last_claim = Some(LastClaim {
            agent: "mac:w0".parse().unwrap(),
            token: ClaimToken::from_hex("cd".repeat(32)).unwrap(),
            epoch: ClaimEpoch::NEVER,
            ended: ClaimEnd::Expired,
        });
        let mut blocked = parts("uwb-3");
        blocked.state = TaskState::Blocked(Blocked {
            reason: "waiting on a review".to_owned(),
            on: BlockedOn::External,
            since: now(),
        });
        let mut done = closed(parts("uwb-4"));
        done.claim_epoch = ClaimEpoch::NEVER.next().unwrap();
        done.last_claim = Some(LastClaim {
            agent: "mac:w1".parse().unwrap(),
            token: ClaimToken::from_hex("ef".repeat(32)).unwrap(),
            epoch: done.claim_epoch,
            ended: ClaimEnd::Released,
        });
        let mut epic = parts("uwb-5");
        epic.kind = TaskKind::Epic;
        for p in [open, taken, blocked, done, epic] {
            let stored = put(&server, &task_of(p)).await;
            assert_eq!(
                store.task(&stored.id).await.unwrap(),
                stored,
                "{}",
                stored.id
            );
        }

        // Not found: a number past the last, and a project that doesn't exist.
        for missing in ["uwb-6", "uwb-100", "nope-1"] {
            let e = store.task(&tid(missing)).await.unwrap_err();
            assert!(
                matches!(&e, StoreError::NotFound(Missing::Task(t)) if t.to_string() == missing),
                "{e:?}"
            );
            assert_eq!(e.exit_code(), ExitCode::NotFound);
        }
    });
}

#[test]
fn a_task_that_breaks_an_invariant_is_reported_not_returned() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "uwb").await;
        // `in_progress` with no claim: the schema accepts it (P0.6), the core never builds it.
        server
            .sql(
                "CREATE task:['uwb', 1] SET project = project:uwb, title = 'bad', \
                 status = 'in_progress', claim_epoch = 1, rev = 1;",
            )
            .await
            .unwrap();
        put(&server, &task_of(parts("uwb-2"))).await;
        for e in [
            store.task(&tid("uwb-1")).await.unwrap_err(),
            store.tasks(&TaskFilter::default()).await.unwrap_err(),
        ] {
            assert!(
                matches!(e, StoreError::Invariant(InvariantViolation::StatusAndClaim)),
                "{e:?}"
            );
            assert_eq!(e.exit_code(), ExitCode::Internal);
        }
        // `ready` never hands the record out, and the rest of the list stands.
        let ready = store.ready(&ready_in("uwb", &[], 10), now()).await.unwrap();
        assert_eq!(ids(&ready), ["uwb-2"]);
        // The healthy neighbour reads fine.
        assert_eq!(store.task(&tid("uwb-2")).await.unwrap().id, tid("uwb-2"));
    });
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one set of tasks, every filter asked of it"
)]
fn tasks_filters_by_project_status_labels_and_claimer_in_id_order() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "uwb").await;
        project(&server, "other").await;
        project(&server, "empty").await;
        let mut all = Vec::new();
        let mut add = |task: muster_core::TaskParts| all.push(task);
        let mut first = parts("uwb-1");
        first.labels = labels(&["x", "y"]);
        add(first);
        let mut second = claimed(parts("uwb-2"), "mac:w1", now() + secs(900));
        second.labels = labels(&["x"]);
        add(second);
        add(closed(parts("uwb-3")));
        add(claimed(parts("uwb-10"), "mac:w2", now() + secs(900)));
        add(parts("other-1"));
        let mut last = parts("other-2");
        last.labels = labels(&["x"]);
        add(last);
        let mut stored = Vec::new();
        for task in all {
            stored.push(put(&server, &task_of(task)).await);
        }
        let want = |names: &[&str]| -> Vec<Task> {
            names
                .iter()
                .map(|n| {
                    stored
                        .iter()
                        .find(|t| t.id.to_string() == *n)
                        .unwrap()
                        .clone()
                })
                .collect()
        };
        let filter = TaskFilter::default;

        // No filter: every project, in id order (project, then the number as a number).
        assert_eq!(
            store.tasks(&filter()).await.unwrap(),
            want(&["other-1", "other-2", "uwb-1", "uwb-2", "uwb-3", "uwb-10"])
        );
        // One project; an existing project with no tasks is empty, not missing.
        assert_eq!(
            store
                .tasks(&TaskFilter {
                    project: Some(key("uwb")),
                    ..filter()
                })
                .await
                .unwrap(),
            want(&["uwb-1", "uwb-2", "uwb-3", "uwb-10"])
        );
        assert_eq!(
            store
                .tasks(&TaskFilter {
                    project: Some(key("empty")),
                    ..filter()
                })
                .await
                .unwrap(),
            []
        );
        // Statuses: any of them.
        assert_eq!(
            store
                .tasks(&TaskFilter {
                    statuses: BTreeSet::from([Status::InProgress, Status::Closed]),
                    ..filter()
                })
                .await
                .unwrap(),
            want(&["uwb-2", "uwb-3", "uwb-10"])
        );
        // Labels: all of them.
        assert_eq!(
            store
                .tasks(&TaskFilter {
                    labels: labels(&["x"]),
                    ..filter()
                })
                .await
                .unwrap(),
            want(&["other-2", "uwb-1", "uwb-2"])
        );
        assert_eq!(
            store
                .tasks(&TaskFilter {
                    labels: labels(&["x", "y"]),
                    ..filter()
                })
                .await
                .unwrap(),
            want(&["uwb-1"])
        );
        // The claimer.
        assert_eq!(
            store
                .tasks(&TaskFilter {
                    claimed_by: Some("mac:w2".parse().unwrap()),
                    ..filter()
                })
                .await
                .unwrap(),
            want(&["uwb-10"])
        );
        // A page, and the one after it.
        let page = |after: Option<&str>| TaskFilter {
            after: after.map(|a| a.parse().unwrap()),
            limit: core::num::NonZeroU32::new(2),
            ..TaskFilter::default()
        };
        let first = store.tasks(&page(None)).await.unwrap();
        assert_eq!(first.len(), 2);
        let last = first[1].id.to_string();
        let second = store.tasks(&page(Some(&last))).await.unwrap();
        assert!(second.iter().all(|t| t.id > first[1].id));
        // Page by page, the pages are the whole list in id order, each task once.
        let mut paged = Vec::new();
        let mut after = None;
        loop {
            let got = store.tasks(&page(after.as_deref())).await.unwrap();
            let Some(end) = got.last() else { break };
            after = Some(end.id.to_string());
            paged.extend(got);
        }
        assert_eq!(
            paged,
            want(&["other-1", "other-2", "uwb-1", "uwb-2", "uwb-3", "uwb-10"])
        );
        // With statuses and no project, `tasks` reads each status's page and merges them: a
        // page is still the first `limit` of the merged list, and the cursor applies to each.
        let held_or_closed = |after: Option<&str>, limit: u32| TaskFilter {
            statuses: BTreeSet::from([Status::InProgress, Status::Closed]),
            after: after.map(|a| a.parse().unwrap()),
            limit: core::num::NonZeroU32::new(limit),
            ..TaskFilter::default()
        };
        for (after, limit, page) in [
            (None, 1, &["uwb-2"][..]),
            (Some("uwb-2"), 1, &["uwb-3"]),
            (Some("uwb-3"), 1, &["uwb-10"]),
            (Some("uwb-10"), 1, &[]),
            (None, 2, &["uwb-2", "uwb-3"]),
            (Some("uwb-3"), 2, &["uwb-10"]),
            (Some("other-2"), 5, &["uwb-2", "uwb-3", "uwb-10"]),
        ] {
            assert_eq!(
                store.tasks(&held_or_closed(after, limit)).await.unwrap(),
                want(page),
                "after {after:?}, limit {limit}"
            );
        }
        // In a project, a cursor is a place in id order: another project's id before it
        // starts at its first task, one after it leaves nothing, and so does a number past
        // its last; a number between two is just that place.
        let in_uwb = |after: &str, limit: u32| TaskFilter {
            project: Some(key("uwb")),
            after: Some(after.parse().unwrap()),
            limit: core::num::NonZeroU32::new(limit),
            ..TaskFilter::default()
        };
        assert_eq!(
            store.tasks(&in_uwb("other-2", 2)).await.unwrap(),
            want(&["uwb-1", "uwb-2"])
        );
        assert_eq!(store.tasks(&in_uwb("zzz-1", 10)).await.unwrap(), []);
        assert_eq!(store.tasks(&in_uwb("uwb-11", 10)).await.unwrap(), []);
        assert_eq!(
            store.tasks(&in_uwb("uwb-4", 10)).await.unwrap(),
            want(&["uwb-10"])
        );
        // All together.
        assert_eq!(
            store
                .tasks(&TaskFilter {
                    project: Some(key("uwb")),
                    statuses: BTreeSet::from([Status::InProgress]),
                    labels: labels(&["x"]),
                    claimed_by: Some("mac:w1".parse().unwrap()),
                    ..TaskFilter::default()
                })
                .await
                .unwrap(),
            want(&["uwb-2"])
        );
        // An unknown project is not an empty list.
        let e = store
            .tasks(&TaskFilter {
                project: Some(key("typo")),
                ..filter()
            })
            .await
            .unwrap_err();
        assert!(
            matches!(&e, StoreError::NotFound(Missing::Project(p)) if p.as_str() == "typo"),
            "{e:?}"
        );
    });
}

/// Task `n` of project `p`, the `i`th, for the paging test below: its status and priority
/// follow neither the id nor each other, and `x` is on the even numbers but never on a
/// blocked task.
fn mixed(p: &str, i: usize, n: usize) -> Task {
    let mut task = parts(&format!("{p}-{n}"));
    task.priority = Priority::try_from(u8::try_from((n * 3 + i) % 5).unwrap()).unwrap();
    match (n * 7 + i) % 5 {
        0 | 1 => {}
        2 => task = claimed(task, "mac:w1", now() + secs(900)),
        3 => {
            task.state = TaskState::Blocked(Blocked {
                reason: "waiting".to_owned(),
                on: BlockedOn::External,
                since: now(),
            });
        }
        _ => task = closed(task),
    }
    if task.state.status() != Status::Blocked && n.is_multiple_of(2) {
        task.labels = labels(&["x"]);
    }
    task_of(task)
}

/// Across projects with statuses, `tasks` runs one query per status, each from the cursor and
/// at most `limit` long, and merges them by id; a page must still be exactly the unsplit
/// list's next `limit` from the cursor. The tasks are spread over three projects whose keys
/// prefix one another, with numbers across 9 and 10 and priorities out of id order (the
/// status index is on `(status, project, priority)`); `blocked` never carries `x`, so with
/// that label one status's page is always empty. Every cursor (each id, and ids before,
/// between and after them) is tried with several limits, and each list is also walked as
/// `GET /v1/tasks` walks it, asking for one more than the page to know whether more follow.
#[test]
fn tasks_with_statuses_across_projects_pages_as_the_unsplit_list_does() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        let projects = ["p", "pg", "pg2"];
        for p in projects {
            project(&server, p).await;
        }
        for (i, p) in projects.iter().enumerate() {
            for n in 1..=12 {
                let _ = put(&server, &mixed(p, i, n)).await;
            }
        }
        // The unsplit read, which must be id order as the Rust `Ord` has it.
        let all = store.tasks(&TaskFilter::default()).await.unwrap();
        assert_eq!(all.len(), 36);
        assert!(all.windows(2).all(|w| w[0].id < w[1].id), "{all:?}");
        let mut cursors: Vec<Option<TaskId>> = vec![None];
        cursors.extend(all.iter().map(|t| Some(t.id.clone())));
        cursors.extend(["a-1", "p-13", "pg-100", "pg2-5", "zzz-1"].map(|c| Some(tid(c))));

        let sets = [
            vec![Status::InProgress],
            vec![Status::InProgress, Status::Closed],
            vec![Status::Open, Status::Blocked],
            vec![Status::Blocked, Status::Closed],
            vec![
                Status::Open,
                Status::InProgress,
                Status::Blocked,
                Status::Closed,
            ],
        ];
        for statuses in sets {
            for label in [&[][..], &["x"]] {
                let filter = |after: Option<&TaskId>, limit: u32| TaskFilter {
                    statuses: statuses.iter().copied().collect(),
                    labels: labels(label),
                    after: after.cloned(),
                    limit: NonZeroU32::new(limit),
                    ..TaskFilter::default()
                };
                let kept: Vec<&Task> = all
                    .iter()
                    .filter(|t| statuses.contains(&t.status()))
                    .filter(|t| label.iter().all(|l| t.labels.contains(*l)))
                    .collect();
                assert!(!kept.is_empty(), "{statuses:?} {label:?}");
                let total = u32::try_from(kept.len()).unwrap();
                for after in &cursors {
                    let rest: Vec<Task> = kept
                        .iter()
                        .filter(|t| after.as_ref().is_none_or(|a| t.id > *a))
                        .map(|t| (*t).clone())
                        .collect();
                    for limit in [1, 2, 3, total - 1, total, total + 1, 500] {
                        let Some(n) = NonZeroU32::new(limit) else {
                            continue;
                        };
                        let want: Vec<Task> = rest.iter().take(n.get() as usize).cloned().collect();
                        assert_eq!(
                            store.tasks(&filter(after.as_ref(), limit)).await.unwrap(),
                            want,
                            "{statuses:?} {label:?} after {after:?} limit {limit}"
                        );
                    }
                }
                // Walked as `GET /v1/tasks` walks it: each task once, in order, and `next`
                // only while more follow.
                for page in [1, 2, 3, total - 1, total, total + 1, 500] {
                    if page == 0 {
                        continue;
                    }
                    let mut walked = Vec::new();
                    let mut after = None;
                    loop {
                        let mut got = store
                            .tasks(&filter(after.as_ref(), page + 1))
                            .await
                            .unwrap();
                        let more = got.len() > page as usize;
                        got.truncate(page as usize);
                        walked.extend(got);
                        assert_eq!(more, walked.len() < kept.len(), "page {page}");
                        if !more {
                            break;
                        }
                        after = walked.last().map(|t| t.id.clone());
                    }
                    assert_eq!(
                        walked,
                        kept.iter().map(|t| (*t).clone()).collect::<Vec<_>>(),
                        "{statuses:?} {label:?} page {page}"
                    );
                }
            }
        }
    });
}

/// In one project, a page is a read of the project's record range from the cursor
/// (docs/testing.md, "A project's page is read in key order"), and it must answer what the
/// read it replaced did: the project's tasks that the filter keeps with an id after the
/// cursor, in id order, the first `limit` of them. The projects' keys prefix one another
/// (`p`, `pg`, `pg2`) and one, `pe`, has no tasks. Every cursor is tried in every project: none,
/// each id, the last id of each project, ids before, between and after the projects, a number
/// past a project's end and a cursor in the empty project; with no limit and with limits of 1 up
/// to 500.
#[test]
fn a_projects_page_is_the_id_order_read_from_any_cursor() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        let projects = ["p", "pe", "pg", "pg2"];
        for p in projects {
            project(&server, p).await;
        }
        for (i, p) in ["p", "pg", "pg2"].iter().enumerate() {
            for n in 1..=12 {
                let _ = put(&server, &mixed(p, i, n)).await;
            }
        }
        let all = store.tasks(&TaskFilter::default()).await.unwrap();
        assert_eq!(all.len(), 36);
        let mut cursors: Vec<Option<TaskId>> = vec![None];
        cursors.extend(all.iter().map(|t| Some(t.id.clone())));
        cursors.extend(
            [
                "a-1", "p-13", "pe-1", "pf-1", "pg-100", "pg2-5", "pg20-1", "zzz-1",
            ]
            .map(|c| Some(tid(c))),
        );
        let mut answered = 0;
        for p in projects {
            for statuses in [
                vec![],
                vec![Status::Open],
                vec![Status::InProgress, Status::Closed],
            ] {
                for label in [&[][..], &["x"]] {
                    let kept: Vec<&Task> = all
                        .iter()
                        .filter(|t| t.id.project.as_str() == p)
                        .filter(|t| statuses.is_empty() || statuses.contains(&t.status()))
                        .filter(|t| label.iter().all(|l| t.labels.contains(*l)))
                        .collect();
                    for after in &cursors {
                        let rest: Vec<Task> = kept
                            .iter()
                            .filter(|t| after.as_ref().is_none_or(|a| t.id > *a))
                            .map(|t| (*t).clone())
                            .collect();
                        for limit in [None, Some(1), Some(2), Some(5), Some(12), Some(500)] {
                            let want: Vec<Task> = rest
                                .iter()
                                .take(limit.map_or(usize::MAX, |n| n as usize))
                                .cloned()
                                .collect();
                            let got = store
                                .tasks(&TaskFilter {
                                    project: Some(key(p)),
                                    statuses: statuses.iter().copied().collect(),
                                    labels: labels(label),
                                    after: after.clone(),
                                    limit: limit.and_then(NonZeroU32::new),
                                    ..TaskFilter::default()
                                })
                                .await
                                .unwrap();
                            assert_eq!(
                                got, want,
                                "{p} {statuses:?} {label:?} after {after:?} limit {limit:?}"
                            );
                            answered += usize::from(!got.is_empty());
                        }
                    }
                }
            }
        }
        // Most of the cases have rows to answer, so the comparison is not of empty lists.
        assert!(answered > 1000, "{answered}");
    });
}

// ---------------------------------------------------------------------------------------------
// Id order (P0.1)
// ---------------------------------------------------------------------------------------------

/// Listing a project returns 1..=n in order, every time: the tasks are created shuffled, the
/// numbers cross the digit boundaries (9, 10, 99, 100), a neighbour project whose key is a
/// prefix of this one's holds tasks too, and the list is read several times, since the
/// unordered scan changed its order between runs (docs/testing.md, "Id order is asked for").
#[test]
fn a_project_lists_its_tasks_in_id_order_whatever_the_order_they_were_created_in() {
    run(|| async {
        let Some((server, store)) = env_on(Storage::SurrealKv).await else {
            return;
        };
        for p in ["ord", "or", "ord2"] {
            project(&server, p).await;
        }
        let mut rng = fastrand::Rng::with_seed(0x1d_0d_e5);
        let mut numbers: Vec<u32> = (1..=120).collect();
        rng.shuffle(&mut numbers);
        let mut neighbours: Vec<u32> = (1..=12).collect();
        rng.shuffle(&mut neighbours);
        // Interleave the three projects' creates.
        let mut creates: Vec<(&str, u32)> = numbers.iter().map(|n| ("ord", *n)).collect();
        creates.extend(neighbours.iter().map(|n| ("or", *n)));
        creates.extend(neighbours.iter().map(|n| ("ord2", *n)));
        rng.shuffle(&mut creates);
        for (p, n) in creates {
            let _ = put(&server, &task_of(parts(&format!("{p}-{n}")))).await;
        }
        let numbers_of =
            |tasks: &[Task]| -> Vec<u32> { tasks.iter().map(|t| t.id.number.get()).collect() };
        for read in 0..6 {
            let listed = store
                .tasks(&TaskFilter {
                    project: Some(key("ord")),
                    ..TaskFilter::default()
                })
                .await
                .unwrap();
            assert_eq!(
                numbers_of(&listed),
                (1..=120).collect::<Vec<_>>(),
                "read {read}"
            );
            assert!(listed.iter().all(|t| t.id.project.as_str() == "ord"));
            // `ready`, with one priority and the ages in creation order, is in age order; its
            // id tie-break shows when ages tie, so it is checked below, but its set is whole.
            let ready = store
                .ready(&ready_in("ord", &[], 1000), now())
                .await
                .unwrap();
            let mut got = numbers_of(&ready);
            got.sort_unstable();
            assert_eq!(got, (1..=120).collect::<Vec<_>>());
        }
        // Across projects: by project key, then by number.
        let everything = store.tasks(&TaskFilter::default()).await.unwrap();
        let mut want: Vec<(String, u32)> = everything
            .iter()
            .map(|t| (t.id.project.to_string(), t.id.number.get()))
            .collect();
        want.sort();
        let got: Vec<(String, u32)> = everything
            .iter()
            .map(|t| (t.id.project.to_string(), t.id.number.get()))
            .collect();
        assert_eq!(got, want);
        assert_eq!(everything.len(), 120 + 12 + 12);
    });
}

/// SurrealQL that creates the open task `p-n` with a 1,000-character criterion (a field no
/// index reads, so the creates stay quick): enough bytes per row that 4.0.1 splits a
/// project's range into several morsels.
fn create_open(p: &str, n: u32) -> String {
    format!(
        "CREATE task:['{p}', {n}] SET project = project:{p}, title = 'test task', \
         status = 'open', priority = 2, labels = [], acceptance = [string::repeat('x', 1000)] \
         RETURN NONE;"
    )
}

/// SurrealQL that closes `p-n`.
fn close(p: &str, n: u32) -> String {
    format!(
        "UPDATE task:['{p}', {n}] SET status = 'closed', outcome = 'done', report = 'done', \
         rev = 2 RETURN NONE;"
    )
}

/// `ord`'s numbers as one read of `sql` answers them.
async fn numbers_read(server: &muster_testkit::surreal::ScratchServer, sql: &str) -> Vec<u64> {
    server.sql(sql).await.unwrap()[0]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_u64().unwrap())
        .collect()
}

/// The rule the walk test rests on, on a range 4.0.1 does cut: `ord`'s bare range of `n` tasks
/// (no `WHERE`), read without a `LIMIT`, holds them all but comes back out of order within 50
/// reads, since at this size 4.0.1 cuts it into morsels and merges them as they finish. That takes
/// a worker, and a read gets one only from the third CPU on (`exec/vm/morsel/places.rs`). The same
/// range with a `LIMIT`, `u32::MAX` or a page, comes back in key order on all 50 reads, since
/// 4.0.1 never cuts a paged read of a record range (`paging_replayable` in
/// `exec/ir/phys/facts.rs`). The store's own filter keeps 4.0.1 from cutting even the unpaged
/// read, so the walk's pages alone would pass if this rule changed; this pair is what fails.
async fn only_a_paged_range_keeps_its_order(
    server: &muster_testkit::surreal::ScratchServer,
    n: u32,
) {
    const RANGE: &str = "SELECT VALUE record::id(id)[1] FROM task:['ord', 0]>..['ord', ..]";
    let all: Vec<u64> = (1..=u64::from(n)).collect();
    let mut disordered = false;
    for _ in 0..50 {
        let mut got = numbers_read(server, RANGE).await;
        disordered = got != all;
        got.sort_unstable();
        assert_eq!(got, all);
        if disordered {
            break;
        }
    }
    assert!(
        disordered,
        "the unpaged range came back in order on every read (it must on a machine of fewer than \
         3 CPUs, where 4.0.1 has no worker for its morsels)"
    );
    for (limit, want) in [(u32::MAX, &all[..]), (501, &all[..501])] {
        for read in 0..50 {
            let got = numbers_read(server, &format!("{RANGE} LIMIT {limit}")).await;
            assert_eq!(got, want, "LIMIT {limit}, read {read}");
        }
    }
}

/// What the walk test does to `ord` between pages, and what it knows of `ord`: the next number
/// to create there and in the neighbours, and which of `ord`'s tasks are open.
struct Churn {
    next: u32,
    neighbour: u32,
    open: BTreeSet<u32>,
    rng: fastrand::Rng,
}

impl Churn {
    /// In one transaction: a task at the end of `ord` and one in each neighbour, then an open
    /// task of `ord` closed on each side of `cursor`. Returns the number created in `ord` and
    /// the one closed ahead of the cursor, if any.
    async fn between_pages(
        &mut self,
        server: &muster_testkit::surreal::ScratchServer,
        cursor: u32,
    ) -> (u32, Option<u32>) {
        let added = self.next;
        let mut sql = create_open("ord", added);
        self.open.insert(added);
        self.next += 1;
        for p in ["or", "ord2"] {
            sql.push_str(&create_open(p, self.neighbour));
        }
        self.neighbour += 1;
        let mut ahead = None;
        for behind in [true, false] {
            let side: Vec<u32> = if behind {
                self.open.range(..=cursor).copied().collect()
            } else {
                self.open.range(cursor + 1..).copied().collect()
            };
            if side.is_empty() {
                continue;
            }
            let n = side[self.rng.usize(..side.len())];
            sql.push_str(&close("ord", n));
            self.open.remove(&n);
            if !behind {
                ahead = Some(n);
            }
        }
        server.sql(&format!("BEGIN; {sql} COMMIT;")).await.unwrap();
        (added, ahead)
    }
}

/// `ord`'s numbers, checking that every task is `ord`'s.
fn ord_numbers(tasks: &[Task]) -> Vec<u32> {
    assert!(tasks.iter().all(|t| t.id.project.as_str() == "ord"));
    tasks.iter().map(|t| t.id.number.get()).collect()
}

/// A project's page is a range scan without `ORDER BY id`, whose order 4.0.1 gives only to a
/// statement that pages (docs/testing.md, "A project's page is read in key order"). Here the
/// pages, walked as `GET /v1/tasks` walks them (one more than the page, to know whether more
/// follow), come back in id order and hold every task once, with or without a status, at
/// several page sizes, while between pages a task is created at the project's end and in each
/// neighbour project (whose keys prefix one another), and an open task is closed behind the
/// cursor and another ahead of it. The list with no limit, which binds `u32::MAX`, is in order
/// too. The pages can't show a change in the rule that orders them, since the store's filter
/// keeps 4.0.1 from cutting even an unpaged read at this size:
/// [`only_a_paged_range_keeps_its_order`] checks the rule itself, on the bare range, which
/// 4.0.1 does cut.
#[test]
fn a_project_pages_in_id_order_while_tasks_are_created_and_closed() {
    const N: u32 = 1000;
    run(|| async {
        let Some((server, store)) = env_on(Storage::SurrealKv).await else {
            return;
        };
        for p in ["ord", "or", "ord2"] {
            project(&server, p).await;
        }
        let mut churn = Churn {
            next: N + 1,
            neighbour: 41,
            open: (1..=N).collect(),
            rng: fastrand::Rng::with_seed(0x0081_0244),
        };
        let mut seeds: Vec<(&str, u32)> = (1..=N).map(|n| ("ord", n)).collect();
        seeds.extend((1..=40).flat_map(|n| [("or", n), ("ord2", n)]));
        churn.rng.shuffle(&mut seeds);
        // One transaction for them all: the store sees them only once they are committed.
        let sql: String = seeds.iter().map(|(p, n)| create_open(p, *n)).collect();
        server.sql(&format!("BEGIN; {sql} COMMIT;")).await.unwrap();
        only_a_paged_range_keeps_its_order(&server, N).await;

        // No limit: `LIMIT u32::MAX`, still paged.
        for read in 0..6 {
            let all = store
                .tasks(&TaskFilter {
                    project: Some(key("ord")),
                    ..TaskFilter::default()
                })
                .await
                .unwrap();
            assert_eq!(
                ord_numbers(&all),
                (1..=N).collect::<Vec<_>>(),
                "read {read}"
            );
        }

        for (statuses, page) in [
            (vec![], 25_u32),
            (vec![], 100),
            (vec![Status::Open], 25),
            (vec![Status::Open], 100),
            (vec![Status::Open, Status::Closed], 500),
            (vec![], 500),
        ] {
            // Open from the start or added during the walk, less those closed ahead of it.
            let mut open_or_added = churn.open.clone();
            let mut walked: Vec<u32> = Vec::new();
            let mut after: Option<TaskId> = None;
            let mut pages = 0;
            loop {
                let mut got = store
                    .tasks(&TaskFilter {
                        project: Some(key("ord")),
                        statuses: statuses.iter().copied().collect(),
                        after: after.clone(),
                        limit: NonZeroU32::new(page + 1),
                        ..TaskFilter::default()
                    })
                    .await
                    .unwrap();
                pages += 1;
                let more = got.len() > page as usize;
                got.truncate(page as usize);
                walked.extend(ord_numbers(&got));
                if !more {
                    break;
                }
                after = got.last().map(|t| t.id.clone());
                let cursor = after.as_ref().unwrap().number.get();
                let (added, closed_ahead) = churn.between_pages(&server, cursor).await;
                open_or_added.insert(added);
                if let Some(n) = closed_ahead {
                    open_or_added.remove(&n);
                }
            }
            let context = format!("{statuses:?}, page {page}, {pages} pages");
            assert!(pages > 2, "{context}");
            assert!(
                walked.windows(2).all(|w| w[0] < w[1]),
                "{context}: {walked:?}"
            );
            // Every task once: without a status, each that exists; with `open`, each open when
            // the walk reached it, which leaves out only those closed ahead of the cursor.
            let want: Vec<u32> = if statuses.is_empty() || statuses.contains(&Status::Closed) {
                (1..churn.next).collect()
            } else {
                open_or_added.into_iter().collect()
            };
            assert_eq!(walked, want, "{context}");
        }
    });
}

/// The same for notes (in commit order, by their place, then by id) and for a task's links,
/// whatever order their rows were created in.
#[test]
fn notes_and_links_come_back_in_their_order_whatever_the_order_they_were_created_in() {
    run(|| async {
        let Some((server, store)) = env_on(Storage::SurrealKv).await else {
            return;
        };
        project(&server, "uwb").await;
        for n in 1..=12 {
            put(&server, &task_of(parts(&format!("uwb-{n}")))).await;
        }
        let mut rng = fastrand::Rng::with_seed(0x0000_7317);
        // Notes: ten, written in a shuffled order, with two sharing a time, each the next
        // commit's.
        let mut order: Vec<i64> = (0..10).collect();
        rng.shuffle(&mut order);
        for i in order {
            let at = now() + secs(i / 2 * 60);
            note(
                &server,
                &Note {
                    task: tid("uwb-1"),
                    author: "mac:w1".parse().unwrap(),
                    kind: NoteKind::Progress,
                    body: format!("note {i}"),
                    created_at: at,
                    source: None,
                },
                place(u32::try_from(i).unwrap() + 2, 0),
            )
            .await;
        }
        for _ in 0..4 {
            let notes = store.notes(&tid("uwb-1")).await.unwrap();
            assert_eq!(notes.len(), 10);
            let times: Vec<Timestamp> = notes.iter().map(|n| n.created_at).collect();
            assert!(times.is_sorted(), "in commit order: {times:?}");
        }
        // Links: edges of every kind, created shuffled, come back by kind, from, to.
        let mut edges = vec![
            (LinkKind::Blocks, "uwb-3", "uwb-1"),
            (LinkKind::Blocks, "uwb-9", "uwb-1"),
            (LinkKind::Blocks, "uwb-10", "uwb-1"),
            (LinkKind::Blocks, "uwb-1", "uwb-2"),
            (LinkKind::ParentOf, "uwb-11", "uwb-1"),
            (LinkKind::RelatesTo, "uwb-1", "uwb-12"),
            (LinkKind::RelatesTo, "uwb-1", "uwb-4"),
            (LinkKind::Duplicates, "uwb-5", "uwb-1"),
            // The same two tasks as a `blocks` edge above: told apart by kind alone.
            (LinkKind::RelatesTo, "uwb-3", "uwb-1"),
        ];
        rng.shuffle(&mut edges);
        for (k, f, t) in &edges {
            relate(&server, *k, f, t).await;
        }
        edges.sort_by_key(|(k, f, t)| (*k, tid(f), tid(t)));
        let want: Vec<_> = edges.iter().map(|(k, f, t)| link(*k, f, t)).collect();
        for _ in 0..4 {
            assert_eq!(store.links(&tid("uwb-1"), limit(1)).await.unwrap(), want);
            // `show` reads them with a query of its own, which orders them in Rust alone.
            let shown = store
                .show(&tid("uwb-1"), &ShowRequest::WHOLE)
                .await
                .unwrap();
            assert_eq!(shown.links, want);
        }
        let position = |from: &str| {
            want.iter()
                .position(|l| l.from().to_string() == from)
                .unwrap()
        };
        assert!(
            position("uwb-9") < position("uwb-10"),
            "9 before 10: numerically"
        );
    });
}

/// The query-text check of docs/testing.md: every query in `read.rs` that returns tasks, links
/// or notes says `ORDER BY`, ending in `id`, so dropping it fails even on a run where the scan
/// happened to come back sorted.
mod query_text {
    use std::path::Path;

    /// The string literals of `source` outside comments, with `\`-newline continuations
    /// joined as the compiler joins them.
    pub(super) fn literals(source: &str) -> Vec<String> {
        let chars: Vec<char> = source.chars().collect();
        let mut out = Vec::new();
        let mut i = 0;
        while i < chars.len() {
            match chars[i] {
                '/' if chars.get(i + 1) == Some(&'/') => {
                    while i < chars.len() && chars[i] != '\n' {
                        i += 1;
                    }
                }
                '\'' => {
                    // A character literal or a lifetime.
                    i += if chars.get(i + 1) == Some(&'\\') {
                        4
                    } else if chars.get(i + 2) == Some(&'\'') {
                        3
                    } else {
                        1
                    };
                }
                '"' => {
                    let mut text = String::new();
                    loop {
                        i += 1;
                        while i < chars.len() && chars[i] != '"' {
                            if chars[i] == '\\' {
                                i += 1;
                                if chars.get(i) == Some(&'\n') {
                                    while chars.get(i).is_some_and(|c| c.is_whitespace()) {
                                        i += 1;
                                    }
                                    continue;
                                }
                            }
                            text.push(chars[i]);
                            i += 1;
                        }
                        i += 1;
                        // `concat!("...", text_len!(), "...")`: the literal goes on after the
                        // spliced expression, which holds no `FROM` or `ORDER BY`.
                        match spliced(&chars, i) {
                            Some(next) => i = next,
                            None => break,
                        }
                    }
                    out.push(text);
                }
                _ => i += 1,
            }
        }
        out
    }

    /// Where the next literal starts when the text at `i` is `, name!(), "`, a macro spliced
    /// between two literals of one `concat!`.
    fn spliced(chars: &[char], mut i: usize) -> Option<usize> {
        let skip = |i: &mut usize| {
            while chars.get(*i).is_some_and(|c| c.is_whitespace()) {
                *i += 1;
            }
        };
        let expect = |i: &mut usize, text: &str| {
            text.chars().all(|c| {
                let ok = chars.get(*i) == Some(&c);
                *i += 1;
                ok
            })
        };
        skip(&mut i);
        if !expect(&mut i, ",") {
            return None;
        }
        skip(&mut i);
        let name = i;
        while chars
            .get(i)
            .is_some_and(|c| c.is_alphanumeric() || *c == '_')
        {
            i += 1;
        }
        if i == name || !expect(&mut i, "!()") {
            return None;
        }
        skip(&mut i);
        if !expect(&mut i, ",") {
            return None;
        }
        skip(&mut i);
        (chars.get(i) == Some(&'"')).then_some(i)
    }

    /// The tables whose rows come back in id order.
    const ORDERED: [&str; 6] = [
        "task",
        "note",
        "blocks",
        "parent_of",
        "relates_to",
        "duplicates",
    ];

    /// What is wrong with the `SELECT`s of `text`: one entry per statement that reads an
    /// ordered table, or a record or a range of one (`task:[...]`), without an `ORDER BY` whose
    /// last key is `id`.
    pub(super) fn unordered(text: &str) -> Vec<String> {
        text.split(';').flat_map(unordered_statement).collect()
    }

    /// [`unordered`] of one statement. Its `(SELECT ...)` subqueries are statements of their
    /// own, checked first; a statement that reads them (`FROM (SELECT ...), (SELECT ...)`)
    /// reads their tables, so it must end its order in `id` too.
    fn unordered_statement(stmt: &str) -> Vec<String> {
        let mut bad = Vec::new();
        let mut outer = String::new();
        let mut reads_ordered = false;
        let mut rest = stmt;
        while let Some(at) = rest.find("(SELECT ") {
            let mut depth = 0_usize;
            let end = rest[at..]
                .char_indices()
                .find_map(|(i, c)| {
                    match c {
                        '(' => depth += 1,
                        ')' => depth -= 1,
                        _ => {}
                    }
                    (depth == 0).then_some(at + i)
                })
                .expect("a subquery's parenthesis is closed");
            let sub = &rest[at + 1..end];
            bad.extend(unordered_statement(sub));
            reads_ordered |= ORDERED.contains(&table_read(sub));
            outer.push_str(&rest[..at]);
            outer.push_str("(subquery)");
            rest = &rest[end + 1..];
        }
        outer.push_str(rest);
        let stmt = outer.as_str();
        let words: Vec<&str> = stmt.split_whitespace().collect();
        if words
            .first()
            .is_none_or(|w| !w.eq_ignore_ascii_case("SELECT"))
        {
            return bad;
        }
        let Some(from) = words.iter().position(|w| w.eq_ignore_ascii_case("FROM")) else {
            return bad;
        };
        let target = words.get(from + 1).copied().unwrap_or("");
        let merges_ordered = reads_ordered && target.contains("(subquery)");
        if !ORDERED.contains(&table_of(target)) && !merges_ordered {
            return bad;
        }
        let order = words
            .iter()
            .position(|w| w.eq_ignore_ascii_case("ORDER"))
            .filter(|o| {
                words
                    .get(o + 1)
                    .is_some_and(|b| b.eq_ignore_ascii_case("BY"))
            });
        let keys: Vec<&str> = order
            .map(|o| {
                words[o + 2..]
                    .iter()
                    .take_while(|w| !["LIMIT", "START"].iter().any(|k| w.eq_ignore_ascii_case(k)))
                    .copied()
                    .collect()
            })
            .unwrap_or_default();
        // The last key of the list, without its `ASC` or `DESC`.
        let joined = keys.join(" ");
        let last = joined
            .rsplit(',')
            .next()
            .and_then(|k| k.split_whitespace().next());
        if last != Some("id") {
            bad.push(stmt.trim().to_owned());
        }
        bad
    }

    /// The table a `SELECT` reads, by the word after its `FROM`.
    fn table_read(stmt: &str) -> &str {
        let words: Vec<&str> = stmt.split_whitespace().collect();
        words
            .iter()
            .position(|w| w.eq_ignore_ascii_case("FROM"))
            .and_then(|from| words.get(from + 1).copied())
            .map_or("", table_of)
    }

    /// The table of the word after `FROM`: `task`, the edge after `$ids->` or `$ids<-`, or the
    /// table of a record range, `task:[$p, $n]>..[$p, ..]`.
    fn table_of(target: &str) -> &str {
        match target.split_once(':') {
            Some((table, _)) => table,
            None => target.rsplit(['>', '-']).next().unwrap_or(target),
        }
    }

    /// Whether `stmt` is the one shape allowed without `ORDER BY id` (docs/testing.md, "A
    /// project's page is read in key order"): a read of a record range, `FROM t:[..]>..[..]`,
    /// with no `ORDER BY`, that ends in `LIMIT $page`, so 4.0.1 delivers the range's key order.
    pub(super) fn paged_range(stmt: &str) -> bool {
        let words: Vec<&str> = stmt.split_whitespace().collect();
        let range = words
            .iter()
            .position(|w| w.eq_ignore_ascii_case("FROM"))
            .and_then(|from| words.get(from + 1))
            .is_some_and(|target| target.contains(":["))
            && stmt.contains("]>..[");
        let ordered = words.iter().any(|w| w.eq_ignore_ascii_case("ORDER"));
        let paged = words.len() >= 2
            && words[words.len() - 2].eq_ignore_ascii_case("LIMIT")
            && words[words.len() - 1] == "$page";
        range && !ordered && paged
    }

    /// Whether `stmt` is the other shape allowed without `ORDER BY id` (docs/testing.md, "Id
    /// order is asked for"): a page of one task's notes, ordered by their place in its history,
    /// `task_rev, task_seq`, which `note_task` holds `UNIQUE`, so `id` would break no tie.
    pub(super) fn history_page(stmt: &str) -> bool {
        let words = stmt.split_whitespace().collect::<Vec<_>>().join(" ");
        let order = "ORDER BY task_rev, task_seq";
        words.contains(" FROM note WHERE task = $id AND ")
            && (words.ends_with(order) || words.ends_with(&format!("{order} LIMIT $page")))
    }

    #[test]
    fn every_task_link_and_note_query_says_order_by_id() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/read.rs");
        let source = std::fs::read_to_string(path).unwrap();
        let queries: Vec<String> = literals(&source)
            .into_iter()
            .filter(|l| l.trim_start().to_ascii_uppercase().starts_with("SELECT"))
            .collect();
        // The scan saw the reads' queries: every ordered table is read.
        let all = queries.join("\n");
        for table in super::query_text::ORDERED {
            assert!(
                all.contains(&format!("FROM {table}"))
                    || all.contains(&format!("->{table}"))
                    || all.contains(&format!("<-{table}")),
                "no query reads {table}: {queries:#?}"
            );
        }
        assert!(queries.len() >= 10, "{queries:#?}");
        let (excepted, bad): (Vec<String>, Vec<String>) = queries
            .iter()
            .flat_map(|q| unordered(q))
            .partition(|stmt| paged_range(stmt) || history_page(stmt));
        assert!(
            bad.is_empty(),
            "queries that don't end their order in `id`: {bad:#?}"
        );
        // The exceptions are two queries, a project's page of `tasks` and a page of `show`'s
        // notes, each in its two projections (whole rows and sizes, GitHub #393 and #443), and
        // no other.
        let (ranges, notes): (Vec<String>, Vec<String>) =
            excepted.into_iter().partition(|q| paged_range(q));
        assert_eq!(
            (ranges.len(), notes.len()),
            (2, 2),
            "{ranges:#?} {notes:#?}"
        );
        assert!(
            ranges
                .iter()
                .all(|q| q.contains("FROM task:[$project_key, $from_number]>..[$project_key, ..]")),
            "{ranges:#?}"
        );
    }

    /// The control: the check must catch a query that lost its `ORDER BY id`, one ordered by
    /// something that isn't id (with or without a direction), and one whose `ORDER BY` is on
    /// another statement, and pass the right ones.
    #[test]
    fn the_check_catches_a_query_without_its_order() {
        for bad in [
            "SELECT * FROM task WHERE project = $project",
            "SELECT * FROM task WHERE project = $project ORDER BY priority",
            "SELECT * FROM note WHERE task = $id ORDER BY created_at",
            "SELECT a FROM $ids->blocks ORDER BY id; SELECT b FROM $ids<-blocks",
            "select * from task order by id desc, priority",
            "SELECT * FROM task ORDER BY created_at DESC",
            "SELECT * FROM note WHERE task = $id ORDER BY created_at ASC LIMIT 5",
            "SELECT * FROM task:[$p, NONE]..=[$p, ..]",
            "SELECT * FROM task:[$p, $n]>..[$p, ..] WHERE a = 1 LIMIT $page",
            // A merge of subqueries: each subquery, and the merge, end their order in `id`.
            "SELECT * FROM array::concat((SELECT * FROM task ORDER BY priority LIMIT $upto), \
             (SELECT * FROM task ORDER BY id LIMIT $upto)) ORDER BY id",
            "SELECT * FROM array::concat((SELECT * FROM task ORDER BY id LIMIT $upto), \
             (SELECT * FROM task ORDER BY id LIMIT $upto)) ORDER BY priority LIMIT $page",
            "SELECT * FROM array::concat((SELECT * FROM task ORDER BY id), (SELECT 1))",
            // The same merge as two `FROM` targets.
            "SELECT * FROM (SELECT * FROM task ORDER BY priority LIMIT $upto), \
             (SELECT * FROM task ORDER BY id LIMIT $upto) ORDER BY id",
            "SELECT * FROM (SELECT * FROM task ORDER BY id LIMIT $upto), \
             (SELECT * FROM task ORDER BY id LIMIT $upto) ORDER BY priority LIMIT $page",
        ] {
            assert_eq!(unordered(bad).len(), 1, "{bad}");
        }
        // The exception: a range read that pages, and nothing near it.
        assert!(paged_range(
            "SELECT * FROM task:[$p, $n]>..[$p, ..] WHERE a = 1 LIMIT $page"
        ));
        for not_excepted in [
            "SELECT * FROM task:[$p, $n]>..[$p, ..] WHERE a = 1",
            "SELECT * FROM task:[$p, NONE]..=[$p, ..] LIMIT $page",
            "SELECT * FROM task WHERE id > $cursor LIMIT $page",
            "SELECT * FROM task:[$p, $n]>..[$p, ..] LIMIT $page START $start",
            "SELECT * FROM task:[$p, $n]>..[$p, ..] ORDER BY priority LIMIT $page",
        ] {
            assert!(!paged_range(not_excepted), "{not_excepted}");
        }
        assert!(history_page(
            "SELECT * FROM note WHERE task = $id AND a = 1 ORDER BY task_rev, task_seq LIMIT $page"
        ));
        for not_excepted in [
            "SELECT * FROM note WHERE task = $id ORDER BY task_rev, task_seq",
            "SELECT * FROM note WHERE task >= $id AND a = 1 ORDER BY task_rev, task_seq",
            "SELECT * FROM note WHERE task = $id AND a = 1 ORDER BY task_rev",
            "SELECT * FROM note WHERE task = $id AND a = 1 ORDER BY created_at",
            "SELECT * FROM task WHERE task = $id AND a = 1 ORDER BY task_rev, task_seq",
        ] {
            assert!(!history_page(not_excepted), "{not_excepted}");
        }
        for good in [
            "SELECT * FROM task ORDER BY id",
            "SELECT * FROM task WHERE a = 1 ORDER BY priority, created_at, id LIMIT $page START $start",
            "SELECT * FROM note ORDER BY created_at, id",
            "SELECT a FROM $ids->blocks ORDER BY id; SELECT b FROM $ids<-blocks ORDER BY id",
            "SELECT * FROM event WHERE task = $id ORDER BY task_rev, task_seq",
            "SELECT * FROM task ORDER BY id DESC",
            "SELECT * FROM note ORDER BY created_at DESC, id ASC LIMIT 1",
            "SELECT * FROM array::concat((SELECT *, f(id) AS k FROM task WHERE (a OR b) \
             ORDER BY priority, id LIMIT $upto), (SELECT * FROM task ORDER BY id LIMIT $upto)) \
             ORDER BY priority, id LIMIT $page START $start",
            "SELECT * FROM (SELECT *, f(id) AS k FROM task WHERE (a OR b) \
             ORDER BY priority, id LIMIT $upto), (SELECT * FROM task ORDER BY id LIMIT $upto) \
             ORDER BY priority, id LIMIT $page START $start",
        ] {
            assert_eq!(unordered(good), Vec::<String>::new(), "{good}");
        }
        let src = r#"
            // "SELECT * FROM task" in a comment
            const A: &str = "SELECT * FROM task \
                ORDER BY id";
            fn f<'a>(x: &'a str) { let c = '"'; }
        "#;
        assert_eq!(literals(src), ["SELECT * FROM task ORDER BY id"]);
    }
}

// ---------------------------------------------------------------------------------------------
// ready
// ---------------------------------------------------------------------------------------------

#[test]
fn ready_follows_the_rules_of_the_lifecycle() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "uwb").await;
        let t = now();
        let mut put_all: Vec<muster_core::TaskParts> = Vec::with_capacity(21);
        // 1: a plain open task. 2: blocked by 3, which is open. 4: blocked by 5, closed.
        put_all.push(parts("uwb-1"));
        put_all.push(parts("uwb-2"));
        put_all.push(parts("uwb-3"));
        put_all.push(parts("uwb-4"));
        put_all.push(closed(parts("uwb-5")));
        // 6: deferred past now; 7: deferral ended exactly now; 8: its parent 9 is deferred.
        let mut p6 = parts("uwb-6");
        p6.defer_until = Some(t + secs(1));
        put_all.push(p6);
        let mut p7 = parts("uwb-7");
        p7.defer_until = Some(t);
        put_all.push(p7);
        put_all.push(parts("uwb-8"));
        let mut p9 = parts("uwb-9");
        p9.defer_until = Some(t + secs(3600));
        p9.kind = TaskKind::Task;
        put_all.push(p9);
        // 10: an epic. 11: claimed, lease live. 12: claimed, lease ended exactly now (a claim
        // can take it over). 13: blocked. 14: closed.
        let mut p10 = parts("uwb-10");
        p10.kind = TaskKind::Epic;
        put_all.push(p10);
        put_all.push(claimed(parts("uwb-11"), "mac:w1", t + secs(1)));
        put_all.push(claimed(parts("uwb-12"), "mac:w1", t));
        let mut p13 = parts("uwb-13");
        p13.state = TaskState::Blocked(Blocked {
            reason: "r".to_owned(),
            on: BlockedOn::Person,
            since: t,
        });
        put_all.push(p13);
        put_all.push(closed(parts("uwb-14")));
        // 15: its grandparent 16 is deferred, its parent 17 isn't: only the direct parent
        // counts. 18: blocked by 19 (blocked status), which doesn't clear it.
        put_all.push(parts("uwb-15"));
        let mut p16 = parts("uwb-16");
        p16.defer_until = Some(t + secs(3600));
        put_all.push(p16);
        put_all.push(parts("uwb-17"));
        put_all.push(parts("uwb-18"));
        let mut p19 = parts("uwb-19");
        p19.state = TaskState::Blocked(Blocked {
            reason: "r".to_owned(),
            on: BlockedOn::Person,
            since: t,
        });
        put_all.push(p19);
        // 20: blocked by 5 (closed) and 3 (open). 21: blocked by 14 (closed), 5 (closed).
        put_all.push(parts("uwb-20"));
        put_all.push(parts("uwb-21"));
        for p in put_all {
            let _ = put(&server, &task_of(p)).await;
        }
        for (k, f, to) in [
            (LinkKind::Blocks, "uwb-3", "uwb-2"),
            (LinkKind::Blocks, "uwb-5", "uwb-4"),
            (LinkKind::ParentOf, "uwb-9", "uwb-8"),
            (LinkKind::ParentOf, "uwb-16", "uwb-17"),
            (LinkKind::ParentOf, "uwb-17", "uwb-15"),
            (LinkKind::Blocks, "uwb-19", "uwb-18"),
            (LinkKind::Blocks, "uwb-5", "uwb-20"),
            (LinkKind::Blocks, "uwb-3", "uwb-20"),
            (LinkKind::Blocks, "uwb-14", "uwb-21"),
            (LinkKind::Blocks, "uwb-5", "uwb-21"),
            // Informational edges change nothing.
            (LinkKind::RelatesTo, "uwb-3", "uwb-1"),
            (LinkKind::Duplicates, "uwb-3", "uwb-6"),
        ] {
            relate(&server, k, f, to).await;
        }
        // Ready: 1 (plain), 3, 4 (its blocker closed), 7 (deferral ended at now), 12 (a
        // lease that ended at now), 15 (only the direct parent's deferral counts), 21 (every
        // blocker closed); in creation order, since their priorities are alike.
        let ready = store.ready(&ready_in("uwb", &[], 100), t).await.unwrap();
        assert_eq!(
            ids(&ready),
            [
                "uwb-1", "uwb-3", "uwb-4", "uwb-7", "uwb-12", "uwb-15", "uwb-21"
            ]
        );
        // Not ready: 2 (an open blocker), 5 (closed), 6 (deferred), 8 (its parent deferred),
        // 9 (deferred), 10 (an epic), 11 (a live lease), 13 (blocked), 14 (closed), 16
        // (deferred), 17 (its parent deferred), 18 (a blocker that is blocked), 19 (blocked),
        // 20 (one open blocker of two).
        // One instant earlier, 7 was still deferred and 12 still leased.
        let before = store
            .ready(&ready_in("uwb", &[], 100), t - secs(1))
            .await
            .unwrap();
        assert_eq!(
            ids(&before),
            ["uwb-1", "uwb-3", "uwb-4", "uwb-15", "uwb-21"]
        );
        // The same, whichever way the project is named.
        let everywhere = store
            .ready(
                &ReadyQuery {
                    project: None,
                    labels: BTreeSet::new(),
                    limit: limit(100),
                },
                t,
            )
            .await
            .unwrap();
        assert_eq!(everywhere, ready);
    });
}

#[test]
fn ready_orders_by_priority_then_age_and_applies_labels_limit_and_project() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        for p in ["uwb", "other"] {
            project(&server, p).await;
        }
        project(&server, "empty").await;
        // Created in this order, so their ages are this order: (id, priority, labels).
        let specs: [(&str, u8, &[&str]); 8] = [
            ("uwb-1", 3, &["a"]),
            ("uwb-2", 1, &["a", "b"]),
            ("uwb-3", 2, &[]),
            ("other-1", 1, &["a"]),
            ("uwb-4", 1, &["b"]),
            ("uwb-5", 0, &["a", "b"]),
            ("uwb-6", 2, &["a"]),
            ("other-2", 4, &[]),
        ];
        let mut stored = Vec::new();
        for (id, priority, l) in specs {
            let mut p = parts(id);
            p.priority = Priority::try_from(priority).unwrap();
            p.labels = labels(l);
            stored.push(put(&server, &task_of(p)).await);
        }
        let store_ref = &store;
        let everything =
            |q: ReadyQuery| async move { ids(&store_ref.ready(&q, now()).await.unwrap()) };
        // Priority first, then the older first.
        assert_eq!(
            everything(ready_in("uwb", &[], 100)).await,
            ["uwb-5", "uwb-2", "uwb-4", "uwb-3", "uwb-6", "uwb-1"]
        );
        // Across projects the same order holds.
        assert_eq!(
            everything(ReadyQuery {
                project: None,
                labels: BTreeSet::new(),
                limit: limit(100)
            })
            .await,
            [
                "uwb-5", "uwb-2", "other-1", "uwb-4", "uwb-3", "uwb-6", "uwb-1", "other-2"
            ]
        );
        // The limit keeps the first of them.
        assert_eq!(
            everything(ready_in("uwb", &[], 2)).await,
            ["uwb-5", "uwb-2"]
        );
        assert_eq!(everything(ready_in("uwb", &[], 1)).await, ["uwb-5"]);
        // Labels: all of them.
        assert_eq!(
            everything(ready_in("uwb", &["a"], 100)).await,
            ["uwb-5", "uwb-2", "uwb-6", "uwb-1"]
        );
        assert_eq!(
            everything(ready_in("uwb", &["a", "b"], 100)).await,
            ["uwb-5", "uwb-2"]
        );
        assert_eq!(
            everything(ready_in("uwb", &["zzz"], 100)).await,
            Vec::<String>::new()
        );
        // A project with nothing in it is an empty list; one that doesn't exist is not found,
        // for a query with no labels and one with, at any limit.
        assert_eq!(
            everything(ready_in("empty", &[], 100)).await,
            Vec::<String>::new()
        );
        for l in [&[][..], &["a"][..]] {
            let e = store
                .ready(&ready_in("typo", l, 1), now())
                .await
                .unwrap_err();
            assert!(
                matches!(&e, StoreError::NotFound(Missing::Project(p)) if p.as_str() == "typo"),
                "{e:?}"
            );
        }
        // The tasks it returns are the stored ones.
        let first = store.ready(&ready_in("uwb", &[], 1), now()).await.unwrap();
        assert_eq!(first, [stored[5].clone()]);
    });
}

/// `ready` reads candidates a page at a time: the first pages hold only tasks that aren't
/// ready, and the ones that are come after, across page boundaries, still in order, in one
/// project and across every project.
#[test]
fn ready_pages_past_candidates_that_are_not_ready() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "big").await;
        // 1: open and blocking the next 450 (older, higher priority), which therefore aren't
        // ready; then 60 plain ones after them.
        let mut script = String::new();
        let mut stored = Vec::new();
        put(&server, &task_of(parts("big-1"))).await;
        for n in 2..=451 {
            let mut p = parts(&format!("big-{n}"));
            p.priority = Priority::URGENT;
            let t = put(&server, &task_of(p)).await;
            writeln!(
                script,
                "RELATE {}->blocks->{};",
                seed::rid(&tid("big-1")),
                seed::rid(&t.id)
            )
            .unwrap();
        }
        server.sql(&script).await.unwrap();
        for n in 452..=511 {
            stored.push(put(&server, &task_of(parts(&format!("big-{n}")))).await);
        }
        let ready = store
            .ready(&ready_in("big", &[], 1000), now())
            .await
            .unwrap();
        // 1 itself is ready too, at priority 2 and the oldest, before the 60.
        let mut want = vec![put_id(1)];
        want.extend((452..=511).map(put_id));
        assert_eq!(ids(&ready), want);
        // A limit inside the first page that holds a ready task.
        let some = store.ready(&ready_in("big", &[], 5), now()).await.unwrap();
        assert_eq!(ids(&some), &want[..5]);
        // Across every project too, where each page reads each live status up to the page's
        // end, not to its size (GitHub #102).
        let everywhere = store
            .ready(
                &ReadyQuery {
                    project: None,
                    labels: BTreeSet::new(),
                    limit: limit(1000),
                },
                now(),
            )
            .await
            .unwrap();
        assert_eq!(ids(&everywhere), want);
    });
}

fn put_id(n: u32) -> String {
    format!("big-{n}")
}

// ---------------------------------------------------------------------------------------------
// ready against muster-core
// ---------------------------------------------------------------------------------------------

/// One random graph's tasks and edges, as the model of what is ready.
struct Graph {
    tasks: Vec<Task>,
    /// `blockers[j]`: the tasks that block `j`.
    blockers: Vec<Vec<usize>>,
    /// `parent[j]`: its parent.
    parent: Vec<Option<usize>>,
    /// The statuses of the records that break an invariant and block `j`: such a record is
    /// never ready itself, but its stored status still counts as a blocker's.
    broken_blockers: Vec<Vec<Status>>,
}

impl Graph {
    /// The tasks `muster_core::assess` calls ready at `now`, the facts read straight off the
    /// model: no store, no query.
    fn ready(&self, now: Timestamp) -> Vec<&Task> {
        self.tasks
            .iter()
            .enumerate()
            .filter(|(j, t)| {
                let statuses: Vec<Status> = self.blockers[*j]
                    .iter()
                    .map(|b| self.tasks[*b].status())
                    .chain(self.broken_blockers[*j].iter().copied())
                    .collect();
                let facts = ReadinessFacts {
                    run_step: None,
                    spawn_round: muster_core::SpawnRound::None,
                    status: t.status(),
                    kind: t.kind,
                    claim: t.claim(),
                    blocker_statuses: &statuses,
                    defer_until: t.defer_until,
                    parent_defer_until: self.parent[*j].and_then(|p| self.tasks[p].defer_until),
                    now,
                };
                matches!(assess(&facts), Readiness::Ready(_))
            })
            .map(|(_, t)| t)
            .collect()
    }
}

/// The answer `ready` should give: the ready tasks with these labels, by priority, then age,
/// then id, at most `limit`.
fn expected<'a>(
    ready: impl IntoIterator<Item = &'a Task>,
    wanted: &BTreeSet<String>,
    limit: usize,
) -> Vec<Task> {
    let mut found: Vec<&Task> = ready
        .into_iter()
        .filter(|t| wanted.is_subset(&t.labels))
        .collect();
    found.sort_by(|a, b| (a.priority, a.created_at, &a.id).cmp(&(b.priority, b.created_at, &b.id)));
    found.into_iter().take(limit).cloned().collect()
}

/// A fixed-seed property test of the rule "`ready` is `muster_core::assess`": for random
/// graphs of tasks of every status and kind, with random blockers, parents and deferrals
/// that fall before, at and after `now`, leases that end before, at and after it, and now
/// and then a record that breaks an invariant (skipped, but still a blocker), the store's
/// answer is the model's, for several label sets and limits, one project and all.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "build the graphs, then ask every query of each"
)]
fn ready_agrees_with_the_cores_readiness_over_random_graphs() {
    const CASES: usize = 14;
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        let t = now();
        let mut rng = fastrand::Rng::with_seed(0x0052_4541_4459);
        let mut graphs = Vec::new();
        for case in 0..CASES {
            let proj = format!("g{case}");
            project(&server, &proj).await;
            let n = rng.usize(6..36);
            let mut tasks = Vec::new();
            for num in 1..=n {
                let mut p = parts(&format!("{proj}-{num}"));
                p.priority = Priority::try_from(rng.u8(0..=4)).unwrap();
                if rng.u8(0..6) == 0 {
                    p.kind = TaskKind::Epic;
                }
                p.labels = ["a", "b", "c"]
                    .into_iter()
                    .filter(|_| rng.bool())
                    .map(str::to_owned)
                    .collect();
                p = match rng.u8(0..10) {
                    0..=4 => p,
                    5..=6 => {
                        let offset = [-100, -1, 0, 1, 100][rng.usize(0..5)];
                        claimed(p, "mac:w1", t + secs(offset))
                    }
                    7 => {
                        p.state = TaskState::Blocked(Blocked {
                            reason: "r".to_owned(),
                            on: BlockedOn::External,
                            since: t,
                        });
                        p
                    }
                    _ => closed(p),
                };
                if rng.u8(0..4) == 0 {
                    p.defer_until = Some(t + secs([-5, -1, 0, 1, 5][rng.usize(0..5)]));
                }
                tasks.push(put(&server, &task_of(p)).await);
            }
            let mut blockers = vec![Vec::new(); n];
            let mut parent = vec![None; n];
            let mut script = String::new();
            let rid = |j: usize| seed::rid(&tasks[j].id);
            for j in 0..n {
                for k in 0..n {
                    if k != j && rng.u8(0..100) < 4 {
                        blockers[j].push(k);
                        write!(script, "RELATE {}->blocks->{};", rid(k), rid(j)).unwrap();
                    }
                }
                if n > 1 && rng.u8(0..100) < 35 {
                    let k = (j + rng.usize(1..n)) % n;
                    parent[j] = Some(k);
                    write!(script, "RELATE {}->parent_of->{};", rid(k), rid(j)).unwrap();
                }
                if rng.u8(0..100) < 10 {
                    let k = (j + rng.usize(1..n)) % n;
                    write!(script, "RELATE {}->relates_to->{};", rid(k), rid(j)).unwrap();
                    write!(script, "RELATE {}->duplicates->{};", rid(j), rid(k)).unwrap();
                }
            }
            // Now and then a record the schema accepts but that breaks an invariant, urgent and
            // with every label so it sorts first for every query: never ready, never counted
            // against the limit, and blocking what it blocks by its stored status.
            let mut broken_blockers = vec![Vec::new(); n];
            if rng.bool() {
                let id = format!("{proj}-{}", n + 1);
                let (status, fields) = [
                    (
                        Status::InProgress,
                        "status = 'in_progress', claim_epoch = 1",
                    ),
                    (
                        Status::Open,
                        "status = 'open', claim_epoch = 1, claim = { agent: 'mac:w1', \
                         token: 'abababababababababababababababababababababababababababababababab', \
                         epoch: 1, \
                         claimed_at: d\"2026-11-24T11:00:00Z\", \
                         lease_until: d\"2026-11-24T13:00:00Z\" }",
                    ),
                    (Status::Blocked, "status = 'blocked'"),
                ][rng.usize(0..3)];
                write!(
                    script,
                    "CREATE {} SET project = project:{proj}, title = 'broken', priority = 0, \
                     labels = ['a', 'b', 'c'], {fields};",
                    seed::rid(&tid(&id))
                )
                .unwrap();
                for (j, b) in broken_blockers.iter_mut().enumerate() {
                    if rng.u8(0..100) < 15 {
                        b.push(status);
                        write!(
                            script,
                            "RELATE {}->blocks->{};",
                            seed::rid(&tid(&id)),
                            rid(j)
                        )
                        .unwrap();
                    }
                }
            }
            server.sql(&script).await.unwrap();
            graphs.push(Graph {
                tasks,
                blockers,
                parent,
                broken_blockers,
            });
        }
        let mut ready_somewhere = 0;
        for (case, g) in graphs.iter().enumerate() {
            let ready = g.ready(t);
            ready_somewhere += ready.len();
            for wanted in [&[][..], &["a"][..], &["a", "b"][..]] {
                for max in [1, 3, 1000] {
                    let q = ready_in(&format!("g{case}"), wanted, max);
                    assert_eq!(
                        store.ready(&q, t).await.unwrap(),
                        expected(ready.iter().copied(), &q.labels, max.try_into().unwrap()),
                        "graph {case}, labels {wanted:?}, limit {max}"
                    );
                }
            }
        }
        // The graphs gave `ready` something to say and something to refuse.
        let total: usize = graphs.iter().map(|g| g.tasks.len()).sum();
        assert!(
            ready_somewhere > total / 10 && ready_somewhere < total,
            "{ready_somewhere}/{total}"
        );
        // All projects at once.
        let all: Vec<Task> = graphs.iter().flat_map(|g| g.ready(t)).cloned().collect();
        for max in [1, 7, 1000] {
            let q = ReadyQuery {
                project: None,
                labels: BTreeSet::new(),
                limit: limit(max),
            };
            assert_eq!(
                store.ready(&q, t).await.unwrap(),
                expected(&all, &BTreeSet::new(), max.try_into().unwrap()),
                "all projects, limit {max}"
            );
        }
    });
}

// ---------------------------------------------------------------------------------------------
// links, notes, events, status
// ---------------------------------------------------------------------------------------------

#[test]
fn graph_walks_both_ways_only_through_dependencies_and_stops_at_cycles() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "uwb").await;
        project(&server, "other").await;
        for id in [
            "uwb-1", "uwb-2", "uwb-3", "uwb-4", "uwb-5", "uwb-6", "other-1",
        ] {
            put(&server, &task_of(parts(id))).await;
        }
        let root = tid("uwb-1");
        let empty = store.graph(&root, limit(3)).await.unwrap();
        assert!(empty.links.is_empty() && !empty.truncated);
        let edges = [
            link(LinkKind::Blocks, "other-1", "uwb-1"),
            link(LinkKind::Blocks, "uwb-1", "uwb-2"),
            // A cycle across kinds. Neither a repeated task nor a second path loses an edge.
            link(LinkKind::Blocks, "uwb-2", "uwb-3"),
            link(LinkKind::ParentOf, "uwb-3", "uwb-1"),
            link(LinkKind::RelatesTo, "uwb-1", "uwb-4"),
            link(LinkKind::Duplicates, "uwb-1", "uwb-5"),
            link(LinkKind::Blocks, "uwb-4", "uwb-5"),
            // Another blocker of uwb-2. It blocks the root only the long way round the cycle:
            // uwb-6, uwb-2, uwb-3, then uwb-3's child, so three hops up.
            link(LinkKind::Blocks, "uwb-6", "uwb-2"),
        ];
        for edge in &edges {
            relate(
                &server,
                edge.kind(),
                &edge.from().to_string(),
                &edge.to().to_string(),
            )
            .await;
        }
        let one = store.graph(&root, limit(1)).await.unwrap();
        assert_eq!(
            one.links,
            [edges[0].clone(), edges[1].clone(), edges[3].clone()]
        );
        assert!(!one.truncated);
        let ids: Vec<_> = one.tasks.iter().map(|t| t.id.to_string()).collect();
        assert_eq!(ids, ["other-1", "uwb-1", "uwb-2", "uwb-3"]);
        let two = store.graph(&root, limit(2)).await.unwrap();
        assert_eq!(two.links, edges[..4]);
        assert!(!two.truncated);
        for depth in [3, u32::MAX] {
            let all = store.graph(&root, limit(depth)).await.unwrap();
            assert_eq!(all.links, [0, 1, 2, 7, 3].map(|i: usize| edges[i].clone()));
            assert!(!all.truncated);
        }
        let err = store.graph(&tid("uwb-99"), limit(1)).await.unwrap_err();
        assert!(matches!(err, StoreError::NotFound(Missing::Task(_))));
    });
}

#[test]
fn graph_says_what_each_task_is_without_its_body() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "uwb").await;
        let mut held = claimed(parts("uwb-1"), "mac:w-1", now());
        held.kind = TaskKind::Epic;
        let mut waiting = parts("uwb-2");
        waiting.body = "long".repeat(1000);
        waiting.state = TaskState::Blocked(Blocked {
            reason: "asked".to_owned(),
            on: BlockedOn::Person,
            since: now(),
        });
        put(&server, &task_of(held)).await;
        put(&server, &task_of(waiting)).await;
        relate(&server, LinkKind::Blocks, "uwb-1", "uwb-2").await;
        let graph = store.graph(&tid("uwb-2"), limit(1)).await.unwrap();
        assert_eq!(
            graph.tasks,
            [
                DependencyTask {
                    id: tid("uwb-1"),
                    title: Title::new("task uwb-1").unwrap(),
                    kind: TaskKind::Epic,
                    status: Status::InProgress,
                    claimed_by: Some("mac:w-1".parse().unwrap()),
                    blocked_on: None,
                },
                DependencyTask {
                    id: tid("uwb-2"),
                    title: Title::new("task uwb-2").unwrap(),
                    kind: TaskKind::Task,
                    status: Status::Blocked,
                    claimed_by: None,
                    blocked_on: Some(BlockedOn::Person),
                },
            ]
        );
    });
}

#[test]
fn graph_flags_the_first_omitted_task_or_link() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "big").await;
        let wide_seed = "
            FOR $n IN 1..514 {
                CREATE type::record('task', ['big', $n]) SET project = project:big, title = 'task';
            };
            FOR $n IN 2..513 {
                RELATE task:['big', 1]->blocks->(type::record('task', ['big', $n]));
            };
        ";
        server.sql(wide_seed).await.unwrap();
        let root = tid("big-1");
        let exact = store.graph(&root, limit(1)).await.unwrap();
        assert_eq!(exact.links.len(), 511);
        assert!(!exact.truncated);
        relate(&server, LinkKind::Blocks, "big-1", "big-513").await;
        let wide = store.graph(&root, limit(1)).await.unwrap();
        assert_eq!(wide.links, exact.links);
        assert!(wide.truncated);

        // A separate dense neighbourhood at depth two: the second hop alone has more
        // than 2048 edges leaving its frontier. Their endpoints still fit comfortably.
        project(&server, "dense").await;
        let dense_seed = "
            FOR $n IN 2..100 {
                CREATE type::record('task', ['dense', $n]) SET project = project:dense, title = 'task';
            };
            FOR $n IN 3..68 {
                RELATE task:['dense', 2]->blocks->(type::record('task', ['dense', $n]));
                LET $from = type::record('task', ['dense', $n]);
                FOR $m IN 68..100 {
                    RELATE $from->blocks->(type::record('task', ['dense', $m]));
                };
            };
        ";
        server.sql(dense_seed).await.unwrap();
        let dense = store.graph(&tid("dense-2"), limit(2)).await.unwrap();
        assert_eq!(dense.links.len(), 2048);
        assert!(dense.truncated);
        assert_eq!(
            dense.links.last().unwrap(),
            &link(LinkKind::Blocks, "dense-64", "dense-98")
        );
    });
}

/// A project far past the limits is answered within a call's deadline, in a bounded answer that
/// says what it left out: open tasks before closed, and no blocked task's reason or body read.
#[test]
fn a_project_graph_is_bounded_in_size_and_time() {
    use muster_core::{DisplayStatus as D, PROJECT_GRAPH_MAX_LINKS, PROJECT_GRAPH_MAX_TASKS};
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "big").await;
        // 2,100 open tasks and 2,400 closed ones, each blocking the next few; an epic over 60
        // and one over 2,399. The last 11 open ones are deferred, and the most urgent. 80 tasks
        // are blocked for 1 MiB of reason each: 80 MiB, past what one reply may hold.
        for (from, to) in [(1, 1500), (1500, 3000), (3000, 4501)] {
            server
                .sql(&format!(
                    "FOR $n IN {from}..{to} {{
                        CREATE type::record('task', ['big', $n]) SET project = project:big,
                            title = string::repeat('t', 200), body = 'b',
                            priority = IF $n > 2089 AND $n < 2101 {{ 0 }} ELSE {{ 2 }},
                            kind = IF $n IN [2000, 2001] {{ 'epic' }} ELSE {{ 'task' }},
                            status = IF $n > 2100 {{ 'closed' }} ELSE IF $n <= 80 {{ 'blocked' }}
                                ELSE {{ 'open' }},
                            defer_until = IF $n > 2089 AND $n < 2101
                                {{ d'2099-01-01T00:00:00Z' }} ELSE {{ NONE }},
                            outcome = IF $n > 2100 {{ 'done' }} ELSE {{ NONE }},
                            blocked = IF $n <= 80 {{ {{ reason: string::repeat('r', 1048576),
                                on: 'person', since: d'2026-12-01T00:00:00Z' }} }} ELSE {{ NONE }}
                            RETURN NONE;
                    }};"
                ))
                .await
                .unwrap();
        }
        server
            .sql(
                "FOR $n IN 1..4490 { FOR $m IN 1..6 {
                    RELATE (type::record('task', ['big', $n]))->blocks
                        ->(type::record('task', ['big', $n + $m])) RETURN NONE;
                }; };
                FOR $n IN 41..101 {
                    RELATE task:['big', 2000]->parent_of->(type::record('task', ['big', $n]))
                        RETURN NONE;
                };
                FOR $n IN 2101..4500 {
                    RELATE task:['big', 2001]->parent_of->(type::record('task', ['big', $n]))
                        RETURN NONE;
                };",
            )
            .await
            .unwrap();
        let ask = |frontier: &[D]| ProjectGraphQuery {
            project: "big".parse().unwrap(),
            frontier: frontier.iter().copied().collect(),
            hops: 6,
        };
        let every = store.project_graph(&ask(&D::ALL), now()).await.unwrap();
        assert_eq!(every.tasks.len(), PROJECT_GRAPH_MAX_TASKS);
        assert_eq!(every.links.len(), PROJECT_GRAPH_MAX_LINKS);
        assert!(every.truncated);
        assert!(every.tasks.iter().all(|t| t.display != D::Closed));
        let on_person = every.tasks.iter().filter(|t| t.display == D::OnPerson);
        assert_eq!(on_person.count(), 80);

        // From the last of the open work, the closed tasks near it are listed, and the epic
        // over all of them is counted.
        let near = ProjectGraphQuery {
            hops: 1,
            ..ask(&[D::Deferred])
        };
        let near = store.project_graph(&near, now()).await.unwrap();
        // The project has more open tasks than are read, so some of a frontier may be missing.
        assert!(near.truncated && !near.closed_truncated);
        let of = |id: &str| near.tasks.iter().find(|t| t.task.id == tid(id)).unwrap();
        assert_eq!(of("big-2090").downstream_open, 10);
        let closed = near.tasks.iter().filter(|t| t.display == D::Closed);
        assert_eq!(closed.count(), 5);
        let counts = SubtaskCounts {
            closed: 2399,
            total: 2399,
        };
        assert_eq!(of("big-2001").subtasks, Some(counts));
    });
}

/// From the default frontier, one task, a chain of the project's own is counted to its end.
#[test]
fn a_project_graph_counts_a_long_chain_of_its_own_whole() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "chain").await;
        server
            .sql(
                "FOR $n IN 1..101 {
                    CREATE type::record('task', ['chain', $n]) SET project = project:chain,
                        title = 'task';
                };
                FOR $n IN 1..100 {
                    RELATE (type::record('task', ['chain', $n]))->blocks
                        ->(type::record('task', ['chain', $n + 1]));
                };",
            )
            .await
            .unwrap();
        let query = ProjectGraphQuery {
            project: "chain".parse().unwrap(),
            frontier: muster_core::DisplayStatus::FRONTIER.into(),
            hops: 2,
        };
        let graph = store.project_graph(&query, now()).await.unwrap();
        let held: Vec<usize> = graph.tasks.iter().map(|t| t.downstream_open).collect();
        assert_eq!(held, [99, 98, 97]);
        assert!(!graph.truncated && !graph.chains_truncated);
    });
}

/// A hop's statements are limited to 2049 rows, so each must be ordered before it is cut:
/// otherwise the walk keeps whichever links the database gave first. Each case here is one
/// task's links, which the database gives in no id order: the blocks that arrive, the blocks
/// that leave and the children. A task has one parent, so that statement is never cut.
#[test]
fn graph_keeps_the_first_links_by_id_when_a_statement_is_cut() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "a1").await;
        project(&server, "epic").await;
        let seed = "
            CREATE type::record('project', 'a-b') SET name = 'a-b', next_number = 1000;
            FOR $n IN 1..1101 {
                CREATE type::record('task', ['a-b', $n]) SET project = type::record('project', 'a-b'), title = 'task';
                CREATE type::record('task', ['a1', $n]) SET project = project:a1, title = 'task';
            };
            FOR $n IN 1..2102 {
                CREATE type::record('task', ['epic', $n]) SET project = project:epic, title = 'task';
            };
            LET $root = type::record('task', ['epic', 1]);
            LET $blocked = type::record('task', ['epic', 2]);
            FOR $n IN 1..1101 {
                RELATE (type::record('task', ['a-b', $n]))->blocks->$blocked;
                RELATE (type::record('task', ['a1', $n]))->blocks->$blocked;
            };
            FOR $n IN 3..2102 {
                RELATE $root->parent_of->(type::record('task', ['epic', $n]));
                RELATE (type::record('task', ['a1', 1]))->blocks->(type::record('task', ['epic', $n]));
            };
        ";
        server.sql(seed).await.unwrap();

        // `-` sorts before `1`, so every kept blocker is in `a-b`, in number order.
        let up = store.graph(&tid("epic-2"), limit(1)).await.unwrap();
        let first: Vec<_> = (1..=511)
            .map(|n| link(LinkKind::Blocks, &format!("a-b-{n}"), "epic-2"))
            .collect();
        assert_eq!(up.links, first);
        assert!(up.truncated);

        let down = store.graph(&tid("epic-1"), limit(1)).await.unwrap();
        let first: Vec<_> = (3..=513)
            .map(|n| link(LinkKind::ParentOf, "epic-1", &format!("epic-{n}")))
            .collect();
        assert_eq!(down.links, first);
        assert!(down.truncated);

        // `epic-2` sorts first of what `a1-1` blocks.
        let blocked = store.graph(&tid("a1-1"), limit(1)).await.unwrap();
        let first: Vec<_> = (2..=512)
            .map(|n| link(LinkKind::Blocks, "a1-1", &format!("epic-{n}")))
            .collect();
        assert_eq!(blocked.links, first);
        assert!(blocked.truncated);
    });
}

#[test]
fn links_reach_depth_hops_around_a_task_in_both_directions() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "uwb").await;
        project(&server, "other").await;
        for n in 1..=9 {
            put(&server, &task_of(parts(&format!("uwb-{n}")))).await;
        }
        put(&server, &task_of(parts("other-1"))).await;
        // 1 is blocked by 5 and blocks 2, which blocks 3, which blocks 4, which 8 blocks; 1 has
        // a parent 6, relates to 7 and duplicates 9; 9 relates to another project's task.
        let edges = [
            (LinkKind::Blocks, "uwb-1", "uwb-2"),
            (LinkKind::Blocks, "uwb-5", "uwb-1"),
            (LinkKind::Blocks, "uwb-2", "uwb-3"),
            (LinkKind::Blocks, "uwb-3", "uwb-4"),
            (LinkKind::Blocks, "uwb-8", "uwb-4"),
            (LinkKind::ParentOf, "uwb-6", "uwb-1"),
            (LinkKind::RelatesTo, "uwb-1", "uwb-7"),
            (LinkKind::Duplicates, "uwb-1", "uwb-9"),
            (LinkKind::RelatesTo, "uwb-9", "other-1"),
        ];
        for (k, f, t) in edges {
            relate(&server, k, f, t).await;
        }
        let around = |center: &'static str, depth: u32, want: &[usize]| {
            let want: Vec<_> = {
                let mut w: Vec<_> = want.iter().map(|i| edges[*i]).collect();
                w.sort_by_key(|(k, f, t)| (*k, tid(f), tid(t)));
                w.into_iter().map(|(k, f, t)| link(k, f, t)).collect()
            };
            let store = &store;
            async move {
                assert_eq!(
                    store.links(&tid(center), limit(depth)).await.unwrap(),
                    want,
                    "{center}, depth {depth}"
                );
            }
        };
        // One hop: the edges that touch it.
        around("uwb-1", 1, &[0, 1, 5, 6, 7]).await;
        // Two: and the edges that touch what those reached (2 and 5, 6, 7, 9).
        around("uwb-1", 2, &[0, 1, 2, 5, 6, 7, 8]).await;
        around("uwb-1", 3, &[0, 1, 2, 3, 5, 6, 7, 8]).await;
        around("uwb-1", 4, &[0, 1, 2, 3, 4, 5, 6, 7, 8]).await;
        // However deep, the walk ends where the graph does.
        around("uwb-1", u32::MAX, &[0, 1, 2, 3, 4, 5, 6, 7, 8]).await;
        // From the middle: 3 touches 2->3 and 3->4; then 1->2 and 8->4.
        around("uwb-3", 1, &[2, 3]).await;
        around("uwb-3", 2, &[0, 2, 3, 4]).await;
        // A task with no edges has no links; another project's edge is reached across.
        around("uwb-9", 1, &[7, 8]).await;
        // An unknown task is not found, and a known one with nothing is an empty list.
        let e = store.links(&tid("uwb-99"), limit(1)).await.unwrap_err();
        assert!(
            matches!(&e, StoreError::NotFound(Missing::Task(t)) if t.to_string() == "uwb-99"),
            "{e:?}"
        );
    });
}

#[test]
fn notes_are_a_tasks_own_oldest_first_and_an_unknown_task_is_not_found() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "uwb").await;
        for n in 1..=2 {
            put(&server, &task_of(parts(&format!("uwb-{n}")))).await;
        }
        let mk = |task: &str, body: &str, kind, at: i64, who: &str| Note {
            task: tid(task),
            author: who.parse().unwrap(),
            kind,
            body: body.to_owned(),
            created_at: now() + secs(at),
            source: None,
        };
        let wanted = [
            mk("uwb-1", "first", NoteKind::Progress, 0, "mac:w1"),
            mk(
                "uwb-1",
                "second, with \"quotes\" and a\nnewline",
                NoteKind::Finding,
                1,
                "debian:w2",
            ),
            mk("uwb-1", "third", NoteKind::Question, 2, "mac:w1"),
            mk("uwb-1", "fourth", NoteKind::Report, 60, "mac:w1"),
        ];
        // Written out of order, with another task's note among them.
        for i in [2, 0, 3, 1] {
            note(&server, &wanted[i], place(u32::try_from(i).unwrap() + 2, 0)).await;
        }
        note(
            &server,
            &mk("uwb-2", "elsewhere", NoteKind::Progress, 1, "mac:w1"),
            place(2, 0),
        )
        .await;
        assert_eq!(store.notes(&tid("uwb-1")).await.unwrap(), wanted);
        assert_eq!(store.notes(&tid("uwb-2")).await.unwrap().len(), 1);
        // A task with no notes has an empty list; an unknown one is not found.
        put(&server, &task_of(parts("uwb-3"))).await;
        assert_eq!(store.notes(&tid("uwb-3")).await.unwrap(), []);
        let e = store.notes(&tid("uwb-4")).await.unwrap_err();
        assert!(
            matches!(&e, StoreError::NotFound(Missing::Task(t)) if t.to_string() == "uwb-4"),
            "{e:?}"
        );
    });
}

fn entry(task: &str, rev: u32, seq: u16, actor: Actor, verb: EventVerb) -> HistoryEntry {
    HistoryEntry {
        id: EventId::new(format!("e{rev}x{seq}{}", task.replace('-', ""))).unwrap(),
        task: Some(EventTask {
            id: tid(task),
            position: HistoryPosition {
                task_rev: revision(rev),
                seq,
            },
        }),
        actor,
        verb,
        before: None,
        after: None,
        at: now() + secs(i64::from(rev) * 10 + i64::from(seq)),
    }
}

fn revision(n: u32) -> Revision {
    let mut r = Revision::FIRST;
    for _ in 1..n {
        r = r.next().unwrap();
    }
    r
}

#[test]
fn events_come_in_commit_order_by_revision_then_place_in_the_commit() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "uwb").await;
        for n in 1..=2 {
            put(&server, &task_of(parts(&format!("uwb-{n}")))).await;
        }
        let agent = |s: &str| Actor::Agent(s.parse::<AgentId>().unwrap());
        let mut created = entry("uwb-1", 1, 0, agent("mac:w1"), EventVerb::Created);
        created.after = Some(serde_json::json!({"title": "task uwb-1", "status": "open"}));
        let mut claimed_e = entry("uwb-1", 2, 0, agent("mac:w1"), EventVerb::Claimed);
        claimed_e.before = Some(serde_json::json!({"status": "open"}));
        claimed_e.after = Some(
            serde_json::json!({"status": "in_progress", "claim": {"agent": "mac:w1", "epoch": 1}}),
        );
        let expired = entry(
            "uwb-1",
            9,
            0,
            Actor::System(SystemActor::Reaper),
            EventVerb::Expired,
        );
        let reopened = entry("uwb-1", 10, 0, agent("debian:w2"), EventVerb::Reopened);
        let noted = entry("uwb-1", 10, 1, agent("debian:w2"), EventVerb::NoteAdded);
        let admin = entry(
            "uwb-1",
            11,
            0,
            Actor::System(SystemActor::Admin),
            EventVerb::Expired,
        );
        let wanted = [created, claimed_e, expired, reopened, noted, admin];
        // Written in a shuffled order, among another task's events; 9 sorts before 10, as
        // numbers (and after 2).
        let mut order: Vec<usize> = (0..wanted.len()).collect();
        fastrand::Rng::with_seed(0x00e7).shuffle(&mut order);
        for i in order {
            let machine = if matches!(wanted[i].actor, Actor::System(_)) {
                "musterd"
            } else {
                "mac"
            };
            seed::event(&server, &wanted[i], machine).await;
        }
        seed::event(
            &server,
            &entry("uwb-2", 1, 0, agent("mac:w1"), EventVerb::Created),
            "mac",
        )
        .await;
        // An event about no task isn't any task's history.
        server
            .sql(
                "CREATE event:⟨about_nothing⟩ SET actor = 'admin', machine = 'musterd', \
                 verb = 'expired', at = time::now();",
            )
            .await
            .unwrap();
        for _ in 0..3 {
            assert_eq!(store.events(&tid("uwb-1")).await.unwrap(), wanted);
        }
        assert_eq!(store.events(&tid("uwb-2")).await.unwrap().len(), 1);
        put(&server, &task_of(parts("uwb-3"))).await;
        assert_eq!(store.events(&tid("uwb-3")).await.unwrap(), []);
        let e = store.events(&tid("uwb-4")).await.unwrap_err();
        assert!(
            matches!(&e, StoreError::NotFound(Missing::Task(t)) if t.to_string() == "uwb-4"),
            "{e:?}"
        );
    });
}

#[test]
fn status_reports_the_servers_version_and_the_newest_schema_version() {
    run(|| async {
        let Some((_server, store)) = env().await else {
            return;
        };
        let status = store.status().await.unwrap();
        let want = std::env::var("MUSTER_SURREAL_VERSION").unwrap_or_else(|_| "4.0.1".to_owned());
        assert_eq!(status.surrealdb_version, want);
        assert_eq!(status.schema_version, SchemaVersion(22));
    });
}

// ---------------------------------------------------------------------------------------------
// K8: show, notes in commit order, records that break a rule, ready's deferral prune
// ---------------------------------------------------------------------------------------------

/// Notes come back in commit order, by their `note_added` event's place, not by their time
/// or their id: two notes of one commit share a `rev` and are told apart by `task_seq`, and
/// a stopped clock, or one that stepped back, changes nothing. Each note's id sorts against
/// its place, and the times all tie but one, which is earlier than the rest, so ordering by
/// `created_at, id` (the old query) would answer `m, a, x, y, z`.
#[test]
fn notes_come_back_in_commit_order_within_a_commit_and_whatever_the_clock_did() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "uwb").await;
        put(&server, &task_of(parts("uwb-1"))).await;
        let n = |body: &str, at: Timestamp| Note {
            task: tid("uwb-1"),
            author: "mac:w1".parse().unwrap(),
            kind: NoteKind::Progress,
            body: body.to_owned(),
            created_at: at,
            source: None,
        };
        let stopped = now();
        let wanted = [
            (
                "note:⟨z⟩",
                n("z: first of one commit", stopped),
                place(2, 0),
            ),
            (
                "note:⟨y⟩",
                n("y: second of that commit", stopped),
                place(2, 1),
            ),
            ("note:⟨x⟩", n("x: the next commit", stopped), place(3, 0)),
            (
                "note:⟨m⟩",
                n("m: the clock stepped back", stopped - secs(60)),
                place(4, 0),
            ),
            ("note:⟨a⟩", n("a: the last commit", stopped), place(5, 0)),
        ];
        for i in [4, 1, 3, 0, 2] {
            let (rid, note, at) = &wanted[i];
            seed::note_as(&server, rid, note, *at).await;
        }
        let want: Vec<Note> = wanted.iter().map(|(_, n, _)| n.clone()).collect();
        assert_eq!(store.notes(&tid("uwb-1")).await.unwrap(), want);
        assert_eq!(
            store
                .show(&tid("uwb-1"), &ShowRequest::WHOLE)
                .await
                .unwrap()
                .notes,
            want
        );
        // The schema keeps two notes from one place, as it does for events.
        let e = server
            .sql(&format!(
                "CREATE note CONTENT {{ task: task:['uwb', 1], author: 'mac:w1', \
                 kind: 'progress', body: 'twin', created_at: d\"{stopped}\", task_rev: 2, \
                 task_seq: 1 }};"
            ))
            .await;
        assert!(e.is_err(), "a second note at (2, 1) was stored");
    });
}

/// `show` answers what `task`, `links` at depth 1, `notes` and `events` answer, and their
/// errors: not found, and a record that breaks an invariant.
#[test]
fn show_answers_the_task_its_links_notes_and_events_as_the_four_reads_do() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "uwb").await;
        for n in 1..=4 {
            put(&server, &task_of(parts(&format!("uwb-{n}")))).await;
        }
        relate(&server, LinkKind::Blocks, "uwb-2", "uwb-1").await;
        relate(&server, LinkKind::RelatesTo, "uwb-1", "uwb-3").await;
        // Two hops out: not in `show`'s links.
        relate(&server, LinkKind::Blocks, "uwb-4", "uwb-2").await;
        let note_one = Note {
            task: tid("uwb-1"),
            author: "mac:w1".parse().unwrap(),
            kind: NoteKind::Finding,
            body: "found it".to_owned(),
            created_at: now(),
            source: None,
        };
        note(&server, &note_one, place(2, 0)).await;
        seed::event(
            &server,
            &entry(
                "uwb-1",
                2,
                0,
                Actor::Agent("mac:w1".parse().unwrap()),
                EventVerb::NoteAdded,
            ),
            "mac",
        )
        .await;
        let id = tid("uwb-1");
        let detail = store.show(&id, &ShowRequest::WHOLE).await.unwrap();
        assert_eq!(detail.task, store.task(&id).await.unwrap());
        assert_eq!(detail.links, store.links(&id, limit(1)).await.unwrap());
        assert_eq!(detail.links.len(), 2);
        assert_eq!(detail.notes, [note_one]);
        assert_eq!(detail.events, store.events(&id).await.unwrap());
        assert_eq!(detail.events.len(), 1);

        let e = store
            .show(&tid("uwb-9"), &ShowRequest::WHOLE)
            .await
            .unwrap_err();
        assert!(
            matches!(&e, StoreError::NotFound(Missing::Task(t)) if t.to_string() == "uwb-9"),
            "{e:?}"
        );
        server
            .sql(
                "CREATE task:['uwb', 5] SET project = project:uwb, title = 'bad', \
                 status = 'open', outcome = 'done', rev = 1;",
            )
            .await
            .unwrap();
        let e = store
            .show(&tid("uwb-5"), &ShowRequest::WHOLE)
            .await
            .unwrap_err();
        assert!(
            matches!(
                e,
                StoreError::Invariant(InvariantViolation::StatusAndOutcome)
            ),
            "{e:?}"
        );
        assert_eq!(e.exit_code(), ExitCode::Internal);
    });
}

/// `show` is one snapshot: while edits land, each one a commit with one event, every answer's
/// events end at the task's own `rev`. Four reads in a row would see an edit between the task
/// and its events now and then.
#[test]
fn show_is_one_snapshot_while_writes_land() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "uwb").await;
        let ctx = |n: u32| muster_store::WriteContext {
            agent: "mac:w1".parse().unwrap(),
            idempotency: muster_core::IdempotencyKey::new(format!("k8-{n}")).unwrap(),
            request_hash: muster_store::RequestHash([3; 32]),
            now: Timestamp::now(),
        };
        let respond = |_: &Task| muster_store::StoredResponse {
            status: 200,
            content_type: "application/json".to_owned(),
            body: Vec::new(),
        };
        let new = muster_store::NewTask {
            project: key("uwb"),
            title: Title::new("watched").unwrap(),
            body: String::new(),
            kind: TaskKind::Task,
            priority: Priority::DEFAULT,
            labels: BTreeSet::new(),
            acceptance: Vec::new(),
            files: Vec::new(),
            blocks: Vec::new(),
            parent: None,
        };
        let created = match store.create_task(&ctx(0), new, &respond).await.unwrap() {
            muster_store::Written::Fresh(t) => t,
            muster_store::Written::Replayed(r) => panic!("{r:?}"),
        };
        let id = created.id.clone();
        let writer = {
            let (store, id) = (store.clone(), id.clone());
            tokio::spawn(async move {
                for n in 1..=40 {
                    let patch = muster_store::TaskPatch {
                        body: Some(format!("edit {n}")),
                        ..muster_store::TaskPatch::default()
                    };
                    let _ = store
                        .edit_task(
                            &ctx(n),
                            &id,
                            patch,
                            muster_core::EditGuard::RespectClaim,
                            &respond,
                        )
                        .await
                        .unwrap();
                }
            })
        };
        let mut seen = BTreeSet::new();
        while !writer.is_finished() {
            let d = store.show(&id, &ShowRequest::WHOLE).await.unwrap();
            let last = d.events.last().unwrap().task.as_ref().unwrap().position;
            assert_eq!(last.task_rev, d.task.rev, "events past the task's rev");
            assert_eq!(
                d.events.len(),
                usize::try_from(d.task.rev.get()).unwrap(),
                "one event per commit"
            );
            seen.insert(d.task.rev);
        }
        writer.await.unwrap();
        // The reads really overlapped the writes: they saw more than the first and last revs.
        assert!(seen.len() > 2, "saw only {seen:?}");
        drop(server);
    });
}

/// A record that breaks an invariant is exit 9 from every read that returns it, and from a
/// write that reads it (see `tests/write.rs`); a row that doesn't decode is
/// `Unavailable` from them, and `ready` skips both and lists the rest.
#[test]
fn a_row_that_doesnt_decode_is_skipped_by_ready_and_refused_by_task() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "uwb").await;
        // Both accepted by the schema, refused by `muster-core`'s types: a title of only
        // spaces, and a claim whose agent isn't an agent id. Both urgent, so they sort first.
        server
            .sql(&format!(
                "CREATE task:['uwb', 1] SET project = project:uwb, title = '   ', priority = 0, \
                 rev = 1; \
                 CREATE task:['uwb', 2] SET project = project:uwb, title = 'held', priority = 0, \
                 status = 'in_progress', claim_epoch = 1, rev = 1, claim = {{ \
                 agent: 'not an agent', token: '{}', epoch: 1, \
                 claimed_at: d'2026-11-24T00:00:00Z', lease_until: d'2026-11-24T00:15:00Z' }};",
                "ab".repeat(32)
            ))
            .await
            .unwrap();
        put(&server, &task_of(parts("uwb-3"))).await;
        let ready = store.ready(&ready_in("uwb", &[], 10), now()).await.unwrap();
        assert_eq!(ids(&ready), ["uwb-3"]);
        // Never counted against the limit either.
        let one = store.ready(&ready_in("uwb", &[], 1), now()).await.unwrap();
        assert_eq!(ids(&one), ["uwb-3"]);
        for bad in ["uwb-1", "uwb-2"] {
            for e in [
                store.task(&tid(bad)).await.unwrap_err(),
                store
                    .show(&tid(bad), &ShowRequest::WHOLE)
                    .await
                    .unwrap_err(),
            ] {
                assert!(matches!(e, StoreError::Unavailable(_)), "{bad}: {e:?}");
                assert_eq!(e.exit_code(), ExitCode::Unreachable);
            }
        }
        let e = store.tasks(&TaskFilter::default()).await.unwrap_err();
        assert!(matches!(e, StoreError::Unavailable(_)), "{e:?}");
        // A filter that leaves the bad rows out reads fine.
        let open_only = TaskFilter {
            statuses: [Status::Open].into(),
            labels: labels(&["none-has-it"]),
            ..TaskFilter::default()
        };
        assert_eq!(store.tasks(&open_only).await.unwrap(), []);
    });
}

/// A malformed run, which the schema takes since `procedure` is `FLEXIBLE`, is its own task's
/// failure: `ready` lists the rest, whether the fault is in a field the rules read or in one
/// the candidates leave out, and `list` can size the page.
#[test]
fn a_malformed_run_is_skipped_by_ready_and_fails_no_page() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "uwb").await;
        for n in 1..=6 {
            put(&server, &task_of(parts(&format!("uwb-{n}")))).await;
        }
        let run = |n: u32, change: &str| {
            format!(
                "UPDATE task:['uwb', {n}] SET priority = 0, procedure = object::extend({{ \
                 name: 'pr', version: 1, step: 'build', since: '2026-11-24T12:00:00Z', round: 1, \
                 rounds: {{ build: 1 }}, heads: [], start: {{}}, evidence: {{}}, authors: [], \
                 breaches: 0 }}, {change});"
            )
        };
        server
            .sql(&format!(
                "CREATE procedure:['uwb', 'pr', 1] SET project = project:uwb, name = 'pr', \
                 version = 1, defined_by = 'mac:a', defined_at = time::now(), \
                 definition = {{ step: [{{ name: 'build', kind: 'work' }}] }}; {}{}{}{}{}",
                run(1, "{ version: 9 }"),
                run(2, "{ report: 5 }"),
                run(3, "{ evidence: 'none' }"),
                run(4, "{ start: { n: [1] } }"),
                run(5, "{}"),
            ))
            .await
            .unwrap();
        for project in [None, Some("uwb")] {
            for limit in [1, 2, 10] {
                let query = ReadyQuery {
                    project: project.map(|p| p.parse().unwrap()),
                    ..ready_in("uwb", &[], limit)
                };
                let ready = store.ready(&query, now()).await.unwrap();
                let want = &["uwb-5", "uwb-6"][..ready.len()];
                assert_eq!(ids(&ready), want);
                assert_eq!(ready.len(), 2.min(usize::try_from(limit).unwrap()));
            }
        }
        for bad in ["uwb-2", "uwb-3", "uwb-4"] {
            assert_eq!(store.text_lens(&[tid(bad)]).await.unwrap().len(), 1);
            let e = store.task(&tid(bad)).await.unwrap_err();
            assert!(matches!(e, StoreError::Unavailable(_)), "{bad}: {e:?}");
        }
    });
}

/// Records whose keys are no task ids, which the schema takes from SQL run by hand, are passed
/// over where they end a full page (200), the place the next page starts from: `ready` across
/// every project, and the scan the notifier starts with, go on to the task after them.
#[test]
fn bad_keys_last_on_a_full_page_are_passed_over_by_ready_and_the_notifiers_scan() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "uwb").await;
        server
            .sql(
                "INSERT INTO task array::map(array::range(1, 198), |$n| { \
                 id: type::record('task', ['uwb', $n]), project: project:uwb, title: 't', \
                 priority: 0, rev: 1 }) RETURN NONE; \
                 CREATE task:odd, task:5, task:['uwb', 'x'] SET project = project:uwb, \
                 title = 'bad', priority = 1, rev = 1; \
                 CREATE task:['uwb', 500] SET project = project:uwb, title = 'last', \
                 priority = 2, rev = 1;",
            )
            .await
            .unwrap();
        let mut want: Vec<String> = (1..=197).map(|n| format!("uwb-{n}")).collect();
        want.push("uwb-500".to_owned());
        let every = ReadyQuery {
            project: None,
            ..ready_in("uwb", &[], 1000)
        };
        let ready = store.ready(&every, now()).await.unwrap();
        assert_eq!(ids(&ready), want);
        let scan = store.ready_revisions(now()).await.unwrap();
        let scanned: Vec<String> = scan.iter().map(|(id, _)| id.to_string()).collect();
        assert_eq!(scanned, want);
    });
}

/// `ready`'s query prunes a task deferred past `now`, and only that: at the instant its
/// deferral ends it is listed, as `assess` lists it, so the prune drops nothing `assess`
/// would hand out.
#[test]
fn ready_prunes_tasks_deferred_past_now_and_lists_them_when_the_deferral_ends() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "uwb").await;
        let deferrals = [
            ("uwb-1", None),
            ("uwb-2", Some(now() - secs(1))),
            ("uwb-3", Some(now())),
            ("uwb-4", Some(now() + SignedDuration::from_nanos(1))),
            ("uwb-5", Some(now() + secs(3600))),
        ];
        for (id, until) in deferrals {
            let mut p = parts(id);
            p.defer_until = until;
            put(&server, &task_of(p)).await;
        }
        let ready = store.ready(&ready_in("uwb", &[], 10), now()).await.unwrap();
        assert_eq!(ids(&ready), ["uwb-1", "uwb-2", "uwb-3"]);
        let later = store
            .ready(&ready_in("uwb", &[], 10), now() + secs(3600))
            .await
            .unwrap();
        assert_eq!(ids(&later).len(), 5);
    });
}

/// The prune is in the query, not left to `assess`: both of `ready`'s queries say it, the one
/// across every project once, for `live_ranges!` to put in each range it merges.
#[test]
fn both_ready_queries_prune_the_deferred() {
    const PRUNE: &str = "(defer_until = NONE OR defer_until <= $now)";
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/read.rs");
    let source = std::fs::read_to_string(path).unwrap();
    for name in ["READY_IN_PROJECT", "READY_EVERYWHERE"] {
        let found: Vec<&str> = source
            .split("const ")
            .filter(|c| c.starts_with(name))
            .collect();
        assert_eq!(found.len(), 1, "{name}");
        let query = found[0].split_once(';').unwrap().0;
        assert_eq!(query.matches(PRUNE).count(), 1, "{query}");
    }
}
