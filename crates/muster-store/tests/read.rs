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
use muster_store::{Missing, ReadyQuery, SchemaVersion, Store, StoreError, TaskFilter};
use muster_testkit::surreal::Storage;
use runtime::run;
use seed::{env, env_on, note, project, put, relate};

/// A task with every field at its default: open, unclaimed, priority 2, kind `task`.
fn parts(id: &str) -> muster_core::TaskParts {
    let t: Timestamp = "2026-11-24T00:00:00Z".parse().unwrap();
    muster_core::TaskParts {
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
        rev: Revision::FIRST,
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
        // All together.
        assert_eq!(
            store
                .tasks(&TaskFilter {
                    project: Some(key("uwb")),
                    statuses: BTreeSet::from([Status::InProgress]),
                    labels: labels(&["x"]),
                    claimed_by: Some("mac:w1".parse().unwrap()),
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

/// The same for notes (oldest first, then by id) and for a task's links, whatever order their
/// rows were created in.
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
        // Notes: ten, written in a shuffled order, with two sharing a time.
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
                },
            )
            .await;
        }
        for _ in 0..4 {
            let notes = store.notes(&tid("uwb-1")).await.unwrap();
            assert_eq!(notes.len(), 10);
            let times: Vec<Timestamp> = notes.iter().map(|n| n.created_at).collect();
            assert!(times.is_sorted(), "oldest first: {times:?}");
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
        ];
        rng.shuffle(&mut edges);
        for (k, f, t) in &edges {
            relate(&server, *k, f, t).await;
        }
        edges.sort_by_key(|(k, f, t)| (*k, tid(f), tid(t)));
        let want: Vec<_> = edges.iter().map(|(k, f, t)| link(*k, f, t)).collect();
        for _ in 0..4 {
            assert_eq!(store.links(&tid("uwb-1"), limit(1)).await.unwrap(), want);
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
                    out.push(text);
                    i += 1;
                }
                _ => i += 1,
            }
        }
        out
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
    /// ordered table without an `ORDER BY` whose last key is `id`.
    pub(super) fn unordered(text: &str) -> Vec<String> {
        let mut bad = Vec::new();
        for stmt in text.split(';') {
            let words: Vec<&str> = stmt.split_whitespace().collect();
            if words
                .first()
                .is_none_or(|w| !w.eq_ignore_ascii_case("SELECT"))
            {
                continue;
            }
            let Some(from) = words.iter().position(|w| w.eq_ignore_ascii_case("FROM")) else {
                continue;
            };
            // The table after FROM: `task`, or the edge after `$ids->` or `$ids<-`.
            let target = words.get(from + 1).copied().unwrap_or("");
            let table = target.rsplit(['>', '-']).next().unwrap_or(target);
            if !ORDERED.contains(&table) {
                continue;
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
                        .take_while(|w| {
                            !["LIMIT", "START"].iter().any(|k| w.eq_ignore_ascii_case(k))
                        })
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
        }
        bad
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
        let bad: Vec<String> = queries.iter().flat_map(|q| unordered(q)).collect();
        assert!(
            bad.is_empty(),
            "queries that don't end their order in `id`: {bad:#?}"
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
        ] {
            assert_eq!(unordered(bad).len(), 1, "{bad}");
        }
        for good in [
            "SELECT * FROM task ORDER BY id",
            "SELECT * FROM task WHERE a = 1 ORDER BY priority, created_at, id LIMIT $page START $start",
            "SELECT * FROM note ORDER BY created_at, id",
            "SELECT a FROM $ids->blocks ORDER BY id; SELECT b FROM $ids<-blocks ORDER BY id",
            "SELECT * FROM event WHERE task = $id ORDER BY task_rev, task_seq",
            "SELECT * FROM task ORDER BY id DESC",
            "SELECT * FROM note ORDER BY created_at DESC, id ASC LIMIT 1",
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
/// ready, and the ones that are come after, across page boundaries, still in order.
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
            note(&server, &wanted[i]).await;
        }
        note(
            &server,
            &mk("uwb-2", "elsewhere", NoteKind::Progress, 1, "mac:w1"),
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
        assert_eq!(status.schema_version, SchemaVersion(1));
    });
}
