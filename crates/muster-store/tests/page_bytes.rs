//! Pages cut by their tasks' text as well as by a count (GitHub #393), against a real
//! `surreal start` (4.0.1): the store's SurrealQL size is `Task::text_len`, `task_page` and
//! `ready_within` answer what the trait's own cut of the whole tasks answers, and the tasks
//! they hand out are whole, though the store chose them by their sizes alone.
//!
//! Rows are written as root with SurrealQL (`support/seed.rs`). Each test skips, with a
//! message, when there is no `surreal` binary (`MUSTER_SURREAL_BIN`), unless
//! `MUSTER_REQUIRE_SURREAL=1`, which CI sets.

#[path = "support/runtime.rs"]
mod runtime;
#[expect(dead_code, reason = "only a subset of seed helpers is used here")]
#[path = "support/seed.rs"]
mod seed;

use core::num::{NonZeroU32, NonZeroU64};
use std::collections::BTreeSet;

use jiff::Timestamp;
use muster_core::{
    Blocked, BlockedOn, Closure, Outcome, Priority, ProjectKey, Revision, Status, Task, TaskId,
    TaskKind, TaskState, Title,
};
use muster_store::{Missing, ReadyQuery, Store, StoreError, TaskFilter, TaskPage, within_bytes};
use runtime::run;
use seed::{env, project, put};

fn at() -> Timestamp {
    "2026-11-24T00:00:00Z".parse().unwrap()
}

/// A task with `body`, and every other field at its default: open, unclaimed, priority 2.
fn parts(id: &str, body: &str) -> muster_core::TaskParts {
    muster_core::TaskParts {
        id: id.parse().unwrap(),
        title: Title::new(format!("task {id}")).unwrap(),
        body: body.to_owned(),
        kind: TaskKind::Task,
        priority: Priority::DEFAULT,
        state: TaskState::Open,
        labels: BTreeSet::new(),
        acceptance: Vec::new(),
        files: Vec::new(),
        last_claim: None,
        claim_epoch: muster_core::ClaimEpoch::NEVER,
        defer_until: None,
        rev: Revision::FIRST,
        created_at: at(),
        updated_at: at(),
    }
}

fn tid(s: &str) -> TaskId {
    s.parse().unwrap()
}

fn key(s: &str) -> ProjectKey {
    s.parse().unwrap()
}

fn bytes(n: u64) -> NonZeroU64 {
    NonZeroU64::new(n).unwrap()
}

fn ids(tasks: &[Task]) -> Vec<String> {
    tasks.iter().map(|t| t.id.to_string()).collect()
}

/// Every text field filled, in more than ASCII, a blocked reason and a closing report: the
/// store's SurrealQL size counts what `Task::text_len` counts, characters and not bytes.
#[test]
fn the_stores_size_of_a_task_is_its_text_len() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "uwb").await;
        let mut full = parts("uwb-1", "Ünïcödé body: ✓ 🛰 done");
        full.labels = ["ops", "ñ"].iter().map(|s| (*s).to_owned()).collect();
        full.acceptance = vec!["it builds".to_owned(), "naïve check".to_owned()];
        full.files = vec!["src/lib.rs".to_owned()];
        let mut blocked = parts("uwb-2", "short");
        blocked.state = TaskState::Blocked(Blocked {
            reason: "waiting on the vendor — ünïcödé".to_owned(),
            on: BlockedOn::External,
            since: at(),
        });
        let mut closed = parts("uwb-3", "");
        closed.state = TaskState::Closed(Closure {
            outcome: Outcome::Done,
            report: Some("the report, ✓".to_owned()),
        });
        let mut stored = Vec::new();
        for p in [full, blocked, closed] {
            stored.push(put(&server, &Task::new(p).unwrap()).await);
        }
        let want: Vec<u64> = stored.iter().map(Task::text_len).collect();
        assert!(want.iter().all(|n| *n > 0), "{want:?}");
        // Characters, not bytes: the bodies have multi-byte characters.
        assert!(stored[0].body.len() as u64 > stored[0].body.chars().count() as u64);
        let order = [tid("uwb-3"), tid("uwb-1"), tid("uwb-2")];
        assert_eq!(
            store.text_lens(&order).await.unwrap(),
            [want[2], want[0], want[1]]
        );
        assert_eq!(store.text_lens(&[]).await.unwrap(), Vec::<u64>::new());
        let missing = store.text_lens(&[tid("uwb-1"), tid("uwb-9")]).await;
        assert!(
            matches!(missing, Err(StoreError::NotFound(Missing::Task(ref id))) if *id == tid("uwb-9")),
            "{missing:?}"
        );
    });
}

/// Tasks with bodies of 0 to 900 characters in two projects, some closed: every page the store
/// cuts by size, at every limit and budget, with and without a project or a status, is the
/// page the trait's own cut of the whole tasks makes, `more` included; and its tasks are whole.
#[test]
fn task_pages_are_the_cut_of_the_whole_tasks() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "uwb").await;
        project(&server, "zed").await;
        for (n, size) in [0_usize, 300, 900, 50, 600, 600, 10, 900, 200]
            .iter()
            .enumerate()
        {
            for proj in ["uwb", "zed"] {
                let mut p = parts(&format!("{proj}-{}", n + 1), &"b".repeat(*size));
                if n % 3 == 2 {
                    p.state = TaskState::Closed(Closure {
                        outcome: Outcome::Done,
                        report: Some("r".repeat(size / 2)),
                    });
                }
                put(&server, &Task::new(p).unwrap()).await;
            }
        }
        let mut checked = 0;
        for project in [None, Some(key("uwb"))] {
            for statuses in [BTreeSet::new(), BTreeSet::from([Status::Open])] {
                for limit in [None, Some(1), Some(2), Some(4), Some(100)] {
                    for budget in [1_u64, 400, 1000, 2500, 100_000] {
                        // Each page in turn, from the start to the end.
                        let mut after = None;
                        loop {
                            let filter = TaskFilter {
                                project: project.clone(),
                                statuses: statuses.clone(),
                                after: after.clone(),
                                limit: limit.map(|n| NonZeroU32::new(n).unwrap()),
                                ..TaskFilter::default()
                            };
                            let got = store.task_page(&filter, bytes(budget)).await.unwrap();
                            let whole = store
                                .tasks(&TaskFilter {
                                    limit: filter.limit.and_then(|n| n.checked_add(1)),
                                    ..filter.clone()
                                })
                                .await
                                .unwrap();
                            let want = TaskPage::cut(whole, filter.limit, bytes(budget));
                            let context = format!(
                                "{project:?} {statuses:?} limit {limit:?} budget {budget} after {after:?}"
                            );
                            assert_eq!(got, want, "{context}");
                            assert!(!got.tasks.is_empty() || !got.more, "{context}");
                            checked += got.tasks.len();
                            if !got.more {
                                break;
                            }
                            after = got.tasks.last().map(|t| t.id.clone());
                        }
                    }
                }
            }
        }
        assert!(checked > 500, "{checked}");
    });
}

/// A small budget makes a page of one task, however large, and `more` while tasks follow; the
/// task is read whole.
#[test]
fn a_page_holds_one_task_past_the_budget_and_says_more_follow() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "uwb").await;
        let mut big = parts("uwb-1", &"x".repeat(5000));
        big.acceptance = vec!["a".repeat(10)];
        big.files = vec!["f.rs".to_owned()];
        let big = put(&server, &Task::new(big).unwrap()).await;
        put(&server, &Task::new(parts("uwb-2", "small")).unwrap()).await;
        let page = store
            .task_page(&TaskFilter::default(), bytes(100))
            .await
            .unwrap();
        assert_eq!(page.tasks, [big]);
        assert!(page.more);
        let last = store
            .task_page(
                &TaskFilter {
                    after: Some(tid("uwb-1")),
                    ..TaskFilter::default()
                },
                bytes(100),
            )
            .await
            .unwrap();
        assert_eq!(ids(&last.tasks), ["uwb-2"]);
        assert!(!last.more);
    });
}

/// `ready` reads its candidates without their large fields, yet hands out whole tasks, and
/// `ready_within` cuts the list as the trait's own cut does.
#[test]
fn ready_hands_out_whole_tasks_and_cuts_by_size() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "uwb").await;
        project(&server, "zed").await;
        let mut stored = Vec::new();
        for (n, size) in [700_usize, 0, 300, 1200, 50].iter().enumerate() {
            for proj in ["uwb", "zed"] {
                let mut p = parts(&format!("{proj}-{}", n + 1), &"r".repeat(*size));
                p.acceptance = vec![format!("criterion {n}")];
                p.files = vec![format!("file{n}.rs")];
                p.priority = Priority::try_from(u8::try_from(n % 3).unwrap()).unwrap();
                stored.push(put(&server, &Task::new(p).unwrap()).await);
            }
        }
        let now: Timestamp = "2026-11-24T12:00:00Z".parse().unwrap();
        for project in [None, Some(key("uwb"))] {
            for limit in [1_u32, 3, 20] {
                let query = ReadyQuery {
                    project: project.clone(),
                    labels: BTreeSet::new(),
                    limit: NonZeroU32::new(limit).unwrap(),
                };
                let all = store.ready(&query, now).await.unwrap();
                assert_eq!(
                    all.len(),
                    (limit as usize).min(if project.is_some() { 5 } else { 10 })
                );
                // Whole: each is the task as stored, body, criteria and file hints included.
                for task in &all {
                    let want = stored.iter().find(|t| t.id == task.id).unwrap();
                    assert_eq!(task, want);
                }
                for budget in [1_u64, 500, 1000, 3000, 100_000] {
                    let got = store
                        .ready_within(&query, now, bytes(budget))
                        .await
                        .unwrap();
                    let mut want = all.clone();
                    want.truncate(within_bytes(all.iter().map(Task::text_len), bytes(budget)));
                    assert_eq!(got, want, "{project:?} limit {limit} budget {budget}");
                }
            }
        }
    });
}
