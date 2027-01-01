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
use core::time::Duration;
use std::collections::BTreeSet;

use jiff::Timestamp;
use muster_core::{
    Blocked, BlockedOn, Closure, HistoryEntry, HistoryPosition, IdempotencyKey, Note, NoteKind,
    Outcome, Priority, ProjectKey, Revision, Status, Task, TaskId, TaskKind, TaskState, Title,
};
use muster_store::migrate;
use muster_store::{
    ConnectOptions, Connection, EditGuard, HistoryRequest, Missing, NewTask, ReadyQuery,
    RequestHash, ShowRequest, Store, StoreError, StoredResponse, SurrealStore, TaskFilter,
    TaskPage, TaskPatch, WriteContext, history_cut, within_bytes,
};
use muster_testkit::mem::{MemClock, MemStore};
use muster_testkit::surreal::{ScratchServer, Storage};
use runtime::run;
use seed::{as_user, env, project, put};

fn at() -> Timestamp {
    "2026-11-24T00:00:00Z".parse().unwrap()
}

/// A task with `body`, and every other field at its default: open, unclaimed, priority 2.
fn parts(id: &str, body: &str) -> muster_core::TaskParts {
    muster_core::TaskParts {
        procedure: None,
        serves: None,
        decisions: Vec::new(),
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
        rank: None,
        rev: Revision::FIRST,
        created_by: None,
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

/// The trait's own `task_page`, which the in-memory store takes as it is, reads one task more
/// than the page's limit, so a page cut by the count alone still says that more follow.
#[test]
fn the_traits_own_page_says_more_follow_past_the_limit() {
    run(|| async {
        let mem = MemStore::new(MemClock::new(at()));
        let ctx = |n: u32| WriteContext {
            agent: "mac:w1".parse().unwrap(),
            idempotency: IdempotencyKey::new(format!("k-{n}")).unwrap(),
            request_hash: RequestHash([1; 32]),
            now: at(),
        };
        let name = "UWB".parse().unwrap();
        let _ = mem
            .create_project(&ctx(0), key("uwb"), name, &stored)
            .await
            .unwrap();
        for n in 1..=3 {
            let task = parts(&format!("uwb-{n}"), "");
            let new = NewTask {
                project: key("uwb"),
                title: task.title,
                body: task.body,
                kind: task.kind,
                priority: task.priority,
                labels: task.labels,
                acceptance: task.acceptance,
                files: task.files,
                blocks: Vec::new(),
                parent: None,
            };
            let _ = mem.create_task(&ctx(n), new, &stored).await.unwrap();
        }
        let mut pages = Vec::new();
        for limit in [1, 2, 3, 4] {
            let filter = TaskFilter {
                limit: NonZeroU32::new(limit),
                ..TaskFilter::default()
            };
            let page = mem.task_page(&filter, bytes(100_000)).await.unwrap();
            pages.push((page.tasks.len(), page.more));
        }
        assert_eq!(pages, [(1, true), (2, true), (3, false), (3, false)]);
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
                // Fixed budgets, and each running total of the list's sizes exactly, where
                // the list must end with the task that reaches it.
                let totals = all.iter().scan(0, |sum, t| {
                    *sum += t.text_len();
                    Some(*sum)
                });
                for budget in [1_u64, 500, 1000, 3000, 100_000].into_iter().chain(totals) {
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

/// At most `most` pieces of text from every class of character, `next` drawing them.
fn text(next: &mut dyn FnMut() -> u64, most: u64) -> String {
    const POOL: &[&str] = &[
        "a",
        "Z",
        "0",
        " ",
        "e\u{301}",
        "a\u{308}\u{304}",
        "ñ",
        "ß",
        "Ω",
        "✓",
        "日本",
        "🛰",
        "𝄞",
        "👨\u{200d}👩\u{200d}👧",
        "🇪🇸",
        "\u{200b}",
        "\u{feff}",
        "'",
        "\"",
        "\\",
        "`",
        "\n",
        "\r\n",
        "\t",
        "{",
        "}",
        "$",
        "⟨",
        "\u{10ffff}",
    ];
    let n = next() % (most + 1);
    (0..n)
        .map(|_| POOL[usize::try_from(next() % POOL.len() as u64).unwrap()])
        .collect()
}

/// A run with random text in its report and its evidence.
fn run_of_text(next: &mut dyn FnMut() -> u64) -> muster_core::Run {
    let fields = |next: &mut dyn FnMut() -> u64| -> serde_json::Value {
        let mut fields = serde_json::Map::new();
        for n in 0..next() % 3 {
            fields.insert(format!("text{n}"), text(next, 30).into());
        }
        fields.insert("n".to_owned(), (next() % 1000).into());
        fields.into()
    };
    let mut run = serde_json::json!({
        "name": "pr", "version": 1, "step": "ci", "since": at(), "round": 1,
        "rounds": {"build": 1, "ci": 1}, "heads": [], "start": fields(next),
        "evidence": {}, "authors": ["mac:a"], "breaches": 0
    });
    let steps = usize::try_from(next() % 3).unwrap();
    for step in ["build", "ci"].iter().take(steps) {
        run["evidence"][step] = serde_json::json!({
            "fields": fields(next), "by": "mac:a", "at": at(), "round": 1
        });
    }
    if next().is_multiple_of(2) {
        run["report"] = text(next, 80).into();
    }
    serde_json::from_value(run).unwrap()
}

/// Up to two decisions of random text, answered and not.
fn decisions_of_text(next: &mut dyn FnMut() -> u64) -> Vec<muster_core::Decision> {
    let mut decisions = Vec::new();
    for n in 0..next() % 3 {
        let options: Vec<String> = (0..next() % 3).map(|_| text(next, 10)).collect();
        let mut decision = serde_json::json!({
            "n": n + 1, "question": text(next, 40), "options": options, "to": "person",
            "by": "mac:a", "at": at()
        });
        if next().is_multiple_of(2) {
            decision["answer"] = text(next, 20).into();
            decision["answered_by"] = "mac:human".into();
            decision["answered_at"] = serde_json::to_value(at()).unwrap();
        }
        decisions.push(serde_json::from_value(decision).unwrap());
    }
    decisions
}

/// The tasks of [`the_stores_size_is_text_len_for_every_class_of_character`]: `uwb-1` with
/// marks, quotes and empty strings, `uwb-2` with a title alone, `uwb-3` to be given criteria
/// over 1 MiB, and `uwb-4` to `uwb-63` of random text, in every state, with and without a run
/// and decisions.
fn varied_tasks() -> Vec<muster_core::TaskParts> {
    // xorshift64, fixed seed: the same tasks on every run.
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut tasks = Vec::new();
    let mut marks = parts(
        "uwb-1",
        "e\u{301}a\u{308}\u{304} 👨\u{200d}👩\u{200d}👧 🇪🇸 \u{feff}",
    );
    marks.labels = ["\u{301}x", "'q\"", "\\b"]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    marks.acceptance = vec![String::new(), "𝄞\r\n".to_owned()];
    marks.files = vec![String::new()];
    tasks.push(marks);
    // Nothing but a title: no body, labels, criteria or file hints.
    tasks.push(parts("uwb-2", ""));
    tasks.push(parts("uwb-3", ""));
    for n in 4..64 {
        let mut p = parts(&format!("uwb-{n}"), &text(&mut next, 200));
        let title = text(&mut next, 40);
        if !title.trim().is_empty() {
            p.title = Title::new(title).unwrap();
        }
        p.labels = (0..next() % 4).map(|_| text(&mut next, 8)).collect();
        p.acceptance = (0..next() % 4).map(|_| text(&mut next, 30)).collect();
        p.files = (0..next() % 3).map(|_| text(&mut next, 20)).collect();
        p.state = match next() % 4 {
            0 => TaskState::Blocked(Blocked {
                reason: text(&mut next, 50),
                on: BlockedOn::Person,
                since: at(),
            }),
            1 => TaskState::Closed(Closure {
                outcome: Outcome::Done,
                report: Some(text(&mut next, 80)),
            }),
            2 => TaskState::Closed(Closure {
                outcome: Outcome::Wontfix,
                report: None,
            }),
            _ => TaskState::Open,
        };
        if next().is_multiple_of(2) {
            p.procedure = Some(Box::new(run_of_text(&mut next)));
        }
        p.decisions = decisions_of_text(&mut next);
        tasks.push(p);
    }
    tasks
}

/// Text in every class of character the size must count as `Task::text_len` does: combining
/// marks (one character each, not one per grapheme), 4-byte characters and ZWJ sequences,
/// zero-width and byte-order marks, quotes and backslashes, line breaks; empty strings, empty
/// and absent fields, labels in a set; and a list of criteria over 1 MiB, past the generation
/// limit some SurrealQL string functions have. Then 60 tasks of random text from those classes
/// in every state, half of them following a procedure and some with decisions, with a fixed seed. The store's size is each task's `text_len`, as written
/// and as read back.
#[test]
fn the_stores_size_is_text_len_for_every_class_of_character() {
    let tasks = varied_tasks();
    run(move || async move {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "uwb").await;
        let mut ids = Vec::new();
        let mut want = Vec::new();
        for p in tasks {
            let task = put(&server, &Task::new(p).unwrap()).await;
            ids.push(task.id.clone());
            want.push(task.text_len());
        }
        // Criteria of 1.1 million characters, 2.5 MB: made in the database, since a request
        // that large is refused.
        server
            .sql(
                "UPDATE task:['uwb', 3] SET acceptance = [string::repeat('ü', 400000), \
                string::repeat('ü', 400000), string::repeat('✓', 300000)];",
            )
            .await
            .unwrap();
        want[2] = store.task(&ids[2]).await.unwrap().text_len();
        assert!(want[2] > 1_100_000, "{}", want[2]);
        assert_eq!(store.text_lens(&ids).await.unwrap(), want);
        for (id, len) in ids.iter().zip(&want) {
            assert_eq!(store.task(id).await.unwrap().text_len(), *len, "{id}");
        }
        // The page queries project the same size: a budget of each task's own size, one task
        // a page, so every page's `more` turns on it.
        let mut after = None;
        for (id, len) in ids.iter().zip(&want) {
            let filter = TaskFilter {
                after: after.clone(),
                ..TaskFilter::default()
            };
            let page = store.task_page(&filter, bytes(*len)).await.unwrap();
            assert_eq!(page.tasks.first().map(|t| &t.id), Some(id));
            // The first task reaches the budget exactly, so the page ends with it.
            assert_eq!(page.tasks.len(), 1, "{id}");
            after = Some(id.clone());
        }
    });
}

/// Paging `list` of open tasks while tasks change between pages: one is created past the
/// cursor, one already sent and one not yet sent are closed (tasks are never deleted), and one
/// not yet sent grows. The ids sent still rise,
/// none is sent twice, and every task that was there throughout is sent: `next` resumes
/// exactly after the last task sent.
#[test]
fn pages_resume_after_the_last_task_sent_while_tasks_change() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        project(&server, "uwb").await;
        for n in 1..=12 {
            put(
                &server,
                &Task::new(parts(&format!("uwb-{n}"), &"s".repeat(300))).unwrap(),
            )
            .await;
        }
        let mut sent: Vec<TaskId> = Vec::new();
        let mut after = None;
        for round in 0.. {
            let filter = TaskFilter {
                project: Some(key("uwb")),
                statuses: BTreeSet::from([Status::Open]),
                after: after.clone(),
                limit: NonZeroU32::new(5),
                ..TaskFilter::default()
            };
            let page = store.task_page(&filter, bytes(700)).await.unwrap();
            assert!(page.tasks.len() <= 5);
            sent.extend(page.tasks.iter().map(|t| t.id.clone()));
            if !page.more {
                break;
            }
            after = page.tasks.last().map(|t| t.id.clone());
            match round {
                0 => {
                    for n in [1, 6] {
                        server
                            .sql(&format!(
                                "UPDATE task:['uwb', {n}] SET status = 'closed', outcome = 'done';"
                            ))
                            .await
                            .unwrap();
                    }
                    put(&server, &Task::new(parts("uwb-13", "new")).unwrap()).await;
                }
                1 => {
                    server
                        .sql("UPDATE task:['uwb', 9] SET body = string::repeat('g', 5000);")
                        .await
                        .unwrap();
                }
                _ => {}
            }
        }
        let want: Vec<TaskId> = [2, 3, 4, 5, 7, 8, 9, 10, 11, 12, 13]
            .iter()
            .map(|n| tid(&format!("uwb-{n}")))
            .collect();
        // uwb-1 was sent before it was closed, uwb-6 closed before it was reached.
        let kept: Vec<TaskId> = sent
            .iter()
            .filter(|id| **id != tid("uwb-1"))
            .cloned()
            .collect();
        assert_eq!(kept, want, "{sent:?}");
        assert!(sent.windows(2).all(|w| w[0] < w[1]), "{sent:?}");
    });
}

fn ctx(n: u8) -> WriteContext {
    WriteContext {
        agent: "mac:w1".parse().unwrap(),
        idempotency: IdempotencyKey::new(format!("history-{n}")).unwrap(),
        request_hash: RequestHash([n; 32]),
        now: at(),
    }
}

fn stored<T>(_: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "text/plain".to_owned(),
        body: Vec::new(),
    }
}

/// The budgets to try on entries of `sizes`: one, and each running total and the numbers on
/// either side of it, so a size the store counts one character differently moves a page.
fn budgets(entries: &[(HistoryPosition, u64)]) -> BTreeSet<u64> {
    let totals = entries.iter().scan(0, |sum, (_, size)| {
        *sum += size;
        Some(*sum)
    });
    totals
        .flat_map(|total| [total.saturating_sub(1), total, total + 1])
        .chain([1])
        .filter(|budget| *budget > 0)
        .collect()
}

/// One list of `id`'s history, its `notes` or its events, read page by page at `limit` and
/// `budget` by following `next`: each page must be as many of `entries` as [`history_cut`]
/// keeps of those left. Answers what the pages held together.
async fn follow(
    store: &SurrealStore,
    id: &TaskId,
    entries: &[(HistoryPosition, u64)],
    notes: bool,
    limit: NonZeroU32,
    budget: NonZeroU64,
) -> (Vec<Note>, Vec<HistoryEntry>) {
    let (mut after, mut start) = (None, 0);
    let mut got = (Vec::new(), Vec::new());
    loop {
        let page = Some(HistoryRequest { after, limit });
        let request = ShowRequest {
            notes: page.filter(|_| notes),
            events: page.filter(|_| !notes),
            bytes: budget,
        };
        let shown = store.show(id, &request).await.unwrap();
        let (keep, next) = history_cut(&entries[start..], limit, budget);
        let at = format!("notes {notes}: limit {limit} budget {budget} from {start}");
        assert_eq!(shown.notes.len() + shown.events.len(), keep, "{at}");
        let want = if notes { (next, None) } else { (None, next) };
        assert_eq!((shown.notes_next, shown.events_next), want, "{at}");
        got.0.extend(shown.notes);
        got.1.extend(shown.events);
        start += keep;
        after = next;
        if after.is_none() {
            return got;
        }
    }
}

/// A task's notes and events, in text of every sort, one of them over 1 MiB: at every budget
/// on or beside the end of an entry, the page the store cuts by its SurrealQL sizes is the cut
/// of the entries' own `text_len` ([`history_cut`]), its entries are whole, and following
/// `next` gives each entry once, in order.
#[test]
fn history_pages_are_the_cut_of_the_whole_history() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        // Writing and sizing a >1 MiB note/body outlasts the store's 2 s deadline on a loaded CI
        // runner; this test checks page cuts, not the deadline.
        let options = ConnectOptions {
            transaction_timeout: Duration::from_secs(30),
            ..as_user(&server, server.musterd().unwrap())
        };
        let store = SurrealStore::open(options).await.unwrap();
        project(&server, "uwb").await;
        put(&server, &Task::new(parts("uwb-1", "")).unwrap()).await;
        let id = tid("uwb-1");
        let texts = [
            "plain".to_owned(),
            "ünïcödé ✓ 🛰".to_owned(),
            "quote \" slash / back \\ tab\t line\n \r \u{1} \u{1f} \u{7f} \u{2028}".to_owned(),
            "relé ".repeat(220_000),
            "the last".to_owned(),
        ];
        for (n, text) in (0..).zip(&texts) {
            let note = store
                .add_note(
                    &ctx(2 * n),
                    &id,
                    NoteKind::Progress,
                    text.clone(),
                    None,
                    &stored,
                )
                .await;
            let _ = note.unwrap();
            let patch = TaskPatch {
                body: Some(text.clone()),
                ..TaskPatch::default()
            };
            let edit = store
                .edit_task(
                    &ctx(2 * n + 1),
                    &id,
                    patch,
                    EditGuard::RespectClaim,
                    &stored,
                )
                .await;
            let _ = edit.unwrap();
        }

        let whole = store.show(&id, &ShowRequest::WHOLE).await.unwrap();
        assert_eq!(whole.notes, store.notes(&id).await.unwrap());
        assert_eq!(whole.events, store.events(&id).await.unwrap());
        assert_eq!((whole.notes_next, whole.events_next), (None, None));
        let events: Vec<_> = whole
            .events
            .iter()
            .map(|e| (e.task.as_ref().unwrap().position, e.text_len()))
            .collect();
        // Each note has its `note_added` event's place.
        let notes: Vec<_> = whole
            .events
            .iter()
            .filter(|e| e.verb == muster_core::EventVerb::NoteAdded)
            .map(|e| e.task.as_ref().unwrap().position)
            .zip(whole.notes.iter().map(Note::text_len))
            .collect();
        assert_eq!((notes.len(), events.len()), (5, 10));

        for limit in [2, 500] {
            let limit = NonZeroU32::new(limit).unwrap();
            for budget in budgets(&notes) {
                let (got, rest) = follow(&store, &id, &notes, true, limit, bytes(budget)).await;
                assert_eq!(got, whole.notes, "limit {limit} budget {budget}");
                assert!(rest.is_empty(), "events not asked for: {rest:?}");
            }
            for budget in budgets(&events) {
                let (rest, got) = follow(&store, &id, &events, false, limit, bytes(budget)).await;
                assert_eq!(got, whole.events, "limit {limit} budget {budget}");
                assert!(rest.is_empty(), "notes not asked for: {rest:?}");
            }
        }

        // A cursor at the last entry, or past it, is an empty last page.
        let past = events.last().map(|(at, _)| *at);
        let page = Some(HistoryRequest {
            after: past,
            limit: NonZeroU32::MIN,
        });
        let request = ShowRequest {
            notes: page,
            events: page,
            bytes: bytes(1),
        };
        let got = store.show(&id, &request).await.unwrap();
        assert!(got.notes.is_empty() && got.events.is_empty());
        assert_eq!((got.notes_next, got.events_next), (None, None));
    });
}
