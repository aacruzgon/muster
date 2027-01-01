//! The text the search index holds, read from SurrealDB (`Store::task_texts` and
//! `Store::index_texts`, docs/search-index.md), against the trait's own reading of it over
//! `task` and `notes`, which `MemStore` uses: the same title, body and newest notes up to
//! `NOTES_BYTES` for each task, each note and body cut at `INDEXED_CHARS`, a task that doesn't
//! exist left out, and the pages of a project holding each task once, in number order, within
//! their byte budget.
//!
//! The tasks and notes are written through both stores' writes, the same in each, so the two
//! number them alike. Notes include ones whose characters are under `NOTES_BYTES` together but
//! whose bytes are over it (SurrealDB's lengths are characters), one over `INDEXED_CHARS`, a
//! body over it, and a task with enough notes that only the newest fit.

#[path = "support/runtime.rs"]
mod runtime;
#[path = "support/s6.rs"]
#[expect(dead_code, reason = "only a subset of s6 helpers is used here")]
mod s6;

use core::num::{NonZeroU32, NonZeroU64};
use std::collections::BTreeSet;

use jiff::Timestamp;
use muster_core::{
    INDEXED_CHARS, NOTES_BYTES, NoteKind, Priority, ProjectKey, ProjectName, TaskId, TaskKind,
    TaskNumber, TaskText, Title, indexed_part,
};
use muster_store::migrate;
use muster_store::{Connection, INDEX_PAGE, Missing, NewTask, Store, StoreError, SurrealStore};
use muster_testkit::mem::{MemClock, MemStore};
use muster_testkit::surreal::{ScratchServer, Storage};
use runtime::run;
use s6::{as_user, ctx, fresh, response};

/// A migrated `surrealkv:` server and a store on it; `None` to skip.
async fn setup() -> Option<(ScratchServer, SurrealStore)> {
    let server = ScratchServer::start_or_skip(Storage::SurrealKv).await?;
    let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    let store = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
        .await
        .unwrap();
    Some((server, store))
}

async fn project<S: Store>(store: &S, key: &str) -> ProjectKey {
    let key: ProjectKey = key.parse().unwrap();
    let name = ProjectName::new(key.as_str()).unwrap();
    let _ = fresh(
        store
            .create_project(&ctx(), key.clone(), name, &response)
            .await
            .unwrap(),
    );
    key
}

async fn task<S: Store>(store: &S, project: &ProjectKey, title: &str, body: &str) -> TaskId {
    let new = NewTask {
        project: project.clone(),
        title: Title::new(title).unwrap(),
        body: body.to_owned(),
        kind: TaskKind::Task,
        priority: Priority::DEFAULT,
        labels: BTreeSet::new(),
        acceptance: Vec::new(),
        files: Vec::new(),
        blocks: Vec::new(),
        parent: None,
    };
    fresh(store.create_task(&ctx(), new, &response).await.unwrap()).id
}

async fn note<S: Store>(store: &S, id: &TaskId, body: &str) {
    let _ = fresh(
        store
            .add_note(
                &ctx(),
                id,
                NoteKind::Progress,
                body.to_owned(),
                None,
                &response,
            )
            .await
            .unwrap(),
    );
}

/// The same writes on `store`: two projects; tasks with no notes, a few, notes over the cap
/// together, one note over it alone, notes of two-byte characters whose bytes pass the cap
/// before their characters do; and enough tasks in `c` for more than one page.
async fn write<S: Store>(store: &S) -> Vec<ProjectKey> {
    let a = project(store, "a").await;
    let b = project(store, "b").await;
    let c = project(store, "c").await;
    let plain = task(store, &a, "Relay restart", "After the outage.").await;
    for n in ["first", "second", "third"] {
        note(store, &plain, &format!("the {n} note")).await;
    }
    let _ = task(store, &a, "No notes", "").await;
    let many = task(store, &a, "Many notes", "body").await;
    // Twenty notes of 70,000 characters: each is cut at the indexed characters, and about
    // sixteen of those fill `NOTES_BYTES`.
    let middle = ["middle"; 18];
    for n in ["oldest"].iter().chain(&middle).chain(&["newest"]) {
        note(store, &many, &format!("{n} {}", "word ".repeat(14_000))).await;
    }
    let large = task(store, &b, "One large note", "").await;
    note(store, &large, "small and old").await;
    note(
        store,
        &large,
        &format!("start {} end", "relay ".repeat(250_000)),
    )
    .await;
    // Cut to 65,536 characters a note, about 131,000 bytes: ten are under `NOTES_BYTES` in
    // characters but over it in bytes. The body is over the indexed characters too.
    let body = "caf\u{e9} ".repeat(20_000);
    let wide = task(store, &b, "Wide characters", &body).await;
    for n in 0..10 {
        note(store, &wide, &format!("n{n} {}", "\u{e9}".repeat(70_000))).await;
    }
    let base = usize::try_from(INDEX_PAGE.get()).unwrap();
    for n in 0..base + 5 {
        let _ = task(store, &c, &format!("task {n}"), "radio").await;
    }
    vec![a, b, c]
}

/// Every page of `project` with `bytes`, read until one comes back empty, checked as it goes.
async fn pages<S: Store>(store: &S, project: &ProjectKey, bytes: u64) -> Vec<Vec<TaskText>> {
    let budget = NonZeroU64::new(bytes).unwrap();
    let mut out = Vec::new();
    let mut after: Option<TaskNumber> = None;
    loop {
        let page = store.index_texts(project, after, budget).await.unwrap();
        let Some(last) = page.last() else {
            break;
        };
        assert!(page.len() <= usize::try_from(INDEX_PAGE.get()).unwrap());
        // Every task past `after`, in number order, so no page holds a task twice and the
        // walk ends (the audit of #478: a page that held `after` again never ended).
        assert!(
            page.windows(2).all(|w| w[0].task.number < w[1].task.number)
                && after.is_none_or(|a| page[0].task.number > a),
            "{project}, {bytes}: after {after:?}"
        );
        // Within the budget, but for the task that reaches it, counted in characters, which
        // SurrealDB counts and which are never more than the bytes `MemStore` counts.
        let before_last: u64 = page[..page.len() - 1].iter().map(chars).sum();
        assert!(before_last < bytes, "{bytes}: {before_last}");
        after = Some(last.task.number);
        out.push(page);
    }
    out
}

/// A text's characters, as SurrealDB's `string::len` counts them.
fn chars(t: &TaskText) -> u64 {
    [&t.title, &t.body, t.notes()]
        .iter()
        .map(|s| u64::try_from(s.chars().count()).unwrap())
        .sum()
}

#[test]
fn surrealdb_reads_each_task_s_text_as_the_trait_reads_it() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let mem = MemStore::new(MemClock::new(Timestamp::now()));
        let projects = write(&store).await;
        assert_eq!(write(&mem).await, projects);

        let mut ids = Vec::new();
        for p in &projects {
            let filter = muster_store::TaskFilter {
                project: Some(p.clone()),
                ..Default::default()
            };
            ids.extend(
                store
                    .tasks(&filter)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|t| t.id),
            );
        }
        // A task that doesn't exist is left out, wherever it is asked for.
        let missing: TaskId = "a-999".parse().unwrap();
        let mut asked = vec![missing.clone()];
        asked.extend(ids.iter().cloned());
        asked.push(missing);
        let got = store.task_texts(&asked).await.unwrap();
        assert_eq!(got.len(), ids.len());
        assert!(got.iter().map(|t| &t.task).eq(ids.iter()));
        let want = mem.task_texts(&asked).await.unwrap();
        for (g, w) in got.iter().zip(&want) {
            assert!(
                g == w,
                "{}: {} and {} bytes of notes",
                g.task,
                g.notes().len(),
                w.notes().len()
            );
        }

        // The notes kept are the newest, up to the cap, and never past it.
        let of = |id: &str| got.iter().find(|t| t.task.to_string() == id).unwrap();
        assert_eq!(
            of("a-1").notes(),
            "the third note\nthe second note\nthe first note\n"
        );
        assert!(!of("a-1").notes_cut());
        let many = of("a-3");
        assert!(many.notes().starts_with("newest ") && many.notes().contains("\nmiddle "));
        assert!(!many.notes().contains("oldest") && many.notes_cut());
        let large = of("b-1");
        let cut = format!("start {} end", "relay ".repeat(250_000));
        assert_eq!(
            large.notes(),
            format!("{}\nsmall and old\n", indexed_part(&cut))
        );
        assert!(!large.notes_cut());
        let wide = of("b-2");
        assert_eq!(wide.body.chars().count(), INDEXED_CHARS);
        // n9 to n2 whole, and nothing of n1 but its line's end: its characters are one word,
        // longer than the room left, and a word is never kept in part. Ten notes' characters
        // fit in 1 MiB, but nine notes' bytes don't.
        assert!(wide.notes().starts_with("n9 ") && wide.notes().contains("\nn2 "));
        assert!(!wide.notes().contains("n1") && !wide.notes().contains("n0"));
        assert!(wide.notes_cut());
        let each = "n2 ".len() + 2 * (INDEXED_CHARS - "n2 ".len());
        assert_eq!(wide.notes().len(), 8 * (each + 1) + 1);
        for t in &got {
            assert!(t.notes().len() <= NOTES_BYTES, "{}", t.task);
        }
    });
}

#[test]
fn a_project_s_pages_hold_each_task_once_in_order_within_their_budget() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let mem = MemStore::new(MemClock::new(Timestamp::now()));
        let projects = write(&store).await;
        let _ = write(&mem).await;
        for p in &projects {
            let filter = muster_store::TaskFilter {
                project: Some(p.clone()),
                ..Default::default()
            };
            let ids: Vec<TaskId> = store
                .tasks(&filter)
                .await
                .unwrap()
                .into_iter()
                .map(|t| t.id)
                .collect();
            let whole = store.task_texts(&ids).await.unwrap();
            for bytes in [1, 1_000, 2_000_000, 64 << 20] {
                let read = pages(&store, p, bytes).await;
                if bytes == 1 {
                    assert!(read.iter().all(|page| page.len() == 1), "{p}");
                }
                let flat: Vec<TaskText> = read.into_iter().flatten().collect();
                assert!(
                    flat == whole,
                    "{p}, {bytes}: {} of {}",
                    flat.len(),
                    whole.len()
                );
                let theirs: Vec<TaskText> =
                    pages(&mem, p, bytes).await.into_iter().flatten().collect();
                assert!(theirs == whole, "{p}, {bytes}");
            }
            if p.as_str() == "c" {
                // More than one page of tasks, whatever the budget.
                assert!(pages(&store, p, 64 << 20).await.len() > 1);
            }
        }
        let unknown: ProjectKey = "zz".parse().unwrap();
        let err = store
            .index_texts(&unknown, None, NonZeroU64::MIN)
            .await
            .unwrap_err();
        assert!(
            matches!(err, StoreError::NotFound(Missing::Project(ref k)) if *k == unknown),
            "{err:?}"
        );
        // Past the last task, nothing.
        let last = TaskNumber::new(NonZeroU32::new(10_000).unwrap());
        let past = store
            .index_texts(&projects[0], Some(last), NonZeroU64::MIN)
            .await
            .unwrap();
        assert_eq!(past, []);
    });
}

#[test]
fn a_page_counts_a_long_body_as_its_indexed_characters() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let p = project(&store, "a").await;
        let _ = task(&store, &p, "long", &"word ".repeat(2 * INDEXED_CHARS / 5)).await;
        let _ = task(&store, &p, "short", "radio").await;
        // Room for the long task as it is indexed, not as it is stored: the next one fits.
        let bytes = NonZeroU64::new(u64::try_from(INDEXED_CHARS).unwrap() + 1_000).unwrap();
        let page = store.index_texts(&p, None, bytes).await.unwrap();
        assert_eq!(page.len(), 2);
    });
}
