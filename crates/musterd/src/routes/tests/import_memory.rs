//! What bounds the memory of imports: the entries of an export's lists, the room all imports
//! share, and one file read into tasks at a time.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::StatusCode;
use futures_util::{FutureExt as _, StreamExt as _, stream};
use muster_api::Method;
use muster_core::ExitCode;
use muster_store::Store as _;
use serde_json::{Value, json};

use super::{App, Reply, Req, auth, config};
use crate::notifier::tests::Hooked;
use crate::routes::import::{ImportGate, MAX_ENTRIES, MAX_LINE_ENTRIES};
use crate::{AppState, router};

const EXPORT: &str = include_str!("../../../../../tests/golden/export.jsonl");
const BEADS: &str = include_str!("../../../../../tests/fixtures/import/beads.jsonl");
const PLAN: &str = include_str!("../../../../../tests/fixtures/import/plan.md");

/// Each format, with a file of it.
const FILES: [(&str, &str); 3] = [
    ("", EXPORT),
    ("?from=beads&project=b", BEADS),
    ("?from=markdown&project=p", PLAN),
];

async fn import(app: &App, query: &str, body: impl Into<Body>) -> Reply {
    let request = Req::new(Method::Post, &format!("/import{query}")).key(&app.fresh_key());
    app.send_body(request, body.into()).await
}

/// A server whose imports run `look` in their transaction, before they write.
fn looking(look: impl Fn(&ImportGate) + Send + 'static) -> App {
    let mut app = App::new();
    let store = Arc::new(Hooked::new(Arc::clone(&app.store)));
    let clock = app.clock.clone();
    let state =
        AppState::new(Arc::clone(&store), config()).with_clock(Arc::new(move || clock.now()));
    let seen = state.clone();
    *store.during_import.lock().unwrap() = Some(Box::new(move || look(seen.imports())));
    app.routes = router(state, auth(&config()));
    app
}

/// Whether an import could start now.
fn has_room(gate: &ImportGate) -> bool {
    gate.room().now_or_never().is_some_and(|room| room.is_ok())
}

/// A body of `chunks`, and how many of them were read.
fn counted(chunks: &[&'static str]) -> (Body, Arc<AtomicUsize>) {
    let read = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&read);
    let chunks = stream::iter(chunks.to_vec()).map(move |chunk| {
        count.fetch_add(1, Ordering::Relaxed);
        Ok::<_, std::io::Error>(Bytes::from_static(chunk.as_bytes()))
    });
    (Body::from_stream(chunks), read)
}

// ---- Entries --------------------------------------------------------------------------------

/// A task of the golden export, with `fields` set, on a line of its own.
fn task_with(fields: &[(&str, Value)]) -> String {
    let mut task: Value = serde_json::from_str(EXPORT.lines().nth(2).unwrap()).unwrap();
    for (name, value) in fields {
        task[*name] = value.clone();
    }
    format!("{task}\n")
}

/// The refusal of `text`, whose next line, never reached, isn't JSON.
async fn refusal(text: &str) -> String {
    let app = App::new();
    let refused = import(&app, "", format!("{text}not json\n")).await;
    assert_eq!(app.store.projects().await.unwrap(), []);
    refused
        .expect_problem(ExitCode::BadInput)
        .detail()
        .to_owned()
}

/// An entry takes many times its size in memory, wherever in a line it is, and whether or not
/// this version knows the field.
#[tokio::test]
async fn an_exports_entries_are_bounded_before_a_line_is_parsed() {
    let over = MAX_LINE_ENTRIES + 1;
    let nested = json!([vec![json!([]); over / 2], vec![json!({"a": 1}); over / 2]]);
    let fields = (0..over + 64).map(|n| (n.to_string(), json!(1)));
    let rounds: Value = fields.collect::<serde_json::Map<_, _>>().into();
    for (name, value) in [
        ("acceptance", json!(vec!["a"; over])),
        ("labels", json!(vec!["a"; over])),
        ("a_newer_field", nested),
        ("procedure", json!({"rounds": rounds})),
    ] {
        let detail = refusal(&task_with(&[(name, value)])).await;
        let says = format!("line 1: a line of an export holds at most {MAX_LINE_ENTRIES} entries");
        assert!(detail.starts_with(&says), "{name}: {detail}");
    }
    // Neither can a line hold them as fields of its own.
    let detail = refusal(&format!("{rounds}\n")).await;
    assert!(detail.contains("a line of an export holds"), "{detail}");
}

#[tokio::test]
async fn an_exports_entries_are_counted_over_all_its_lines() {
    let line = task_with(&[("acceptance", json!(vec!["a"; MAX_LINE_ENTRIES]))]);
    let full = MAX_ENTRIES / MAX_LINE_ENTRIES;
    let detail = refusal(&line.repeat(full + 1)).await;
    let says = format!(
        "line {}: an export holds at most {MAX_ENTRIES} entries",
        full + 1
    );
    assert!(detail.starts_with(&says), "{detail}");
}

/// Both limits are reached and not passed: the fields that every line has don't count, or
/// ordinary files would come near them.
#[tokio::test]
async fn an_export_at_the_limits_of_its_entries_is_imported() {
    let app = App::new();
    let mut project: Value = serde_json::from_str(EXPORT.lines().next().unwrap()).unwrap();
    project["repos"] = json!([]);
    let tasks = MAX_ENTRIES / MAX_LINE_ENTRIES;
    project["next_number"] = json!(tasks + 1);
    let mut file = format!("{project}\n");
    let criteria = json!(vec!["a"; MAX_LINE_ENTRIES]);
    for n in 1..=tasks {
        let id = json!(format!("uwb-{n}"));
        file += &task_with(&[("id", id), ("acceptance", criteria.clone())]);
    }
    import(&app, "", file).await.expect(StatusCode::OK);
}

// ---- Room -----------------------------------------------------------------------------------

/// The files of two imports are all that `musterd` holds. Another's stays with its client,
/// and if no room comes free it is taken and dropped, so the client reads the answer.
#[tokio::test(start_paused = true)]
async fn an_import_without_room_is_answered_busy_and_its_file_not_kept() {
    let app = App::new();
    let gate = app.state.imports();
    let mut held = Vec::new();
    while let Some(room) = gate.room().now_or_never() {
        held.push(room.unwrap());
    }
    assert_eq!(held.len(), 2);
    for (query, _) in FILES {
        let (body, read) = counted(&["not", "a", "file"]);
        let asked = tokio::time::Instant::now();
        let mut answer = Box::pin(import(&app, query, body));
        assert!((&mut answer).now_or_never().is_none());
        assert_eq!(read.load(Ordering::Relaxed), 0, "read before it had room");
        let refused = answer.await;
        let problem = refused.expect_problem(ExitCode::Busy);
        assert!(problem.detail().contains("too many files"), "{problem:?}");
        assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(asked.elapsed().as_secs(), 5);
        assert_eq!(read.load(Ordering::Relaxed), 3, "the client is cut off");
    }
    assert_eq!(app.store.projects().await.unwrap(), []);
    // One that waits goes on when room comes free, and gives it back.
    let (reply, ()) = tokio::join!(import(&app, "", EXPORT), async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        held.pop();
    });
    reply.expect(StatusCode::OK);
    assert!(has_room(gate));
}

/// The transaction holds the whole file, and more while it writes it. The turn to read files
/// is free by then.
#[tokio::test]
async fn an_import_keeps_its_room_and_not_its_turn_in_its_transaction() {
    for (query, file) in FILES {
        let looked = Arc::new(AtomicUsize::new(0));
        let look = Arc::clone(&looked);
        let app = looking(move |gate| {
            look.fetch_add(1, Ordering::Relaxed);
            assert!(gate.turn().now_or_never().is_some_and(|turn| turn.is_ok()));
            let mut others = Vec::new();
            while let Some(room) = gate.room().now_or_never() {
                others.push(room.unwrap());
            }
            assert_eq!(others.len(), 1, "beside this import");
        });
        import(&app, query, file).await.expect(StatusCode::OK);
        assert_eq!(looked.load(Ordering::Relaxed), 1, "{query}");
    }
}

/// A small file gives back most of its room once it is read. Even the smallest keeps some.
#[tokio::test]
async fn a_file_keeps_room_by_its_size() {
    let gate = ImportGate::default();
    let at_once = |bytes: usize| {
        let mut held = Vec::new();
        while let Some(room) = gate.room().now_or_never() {
            let mut room = room.unwrap();
            room.fit(bytes);
            held.push(room);
        }
        held.len()
    };
    // The last few start only when there is room for the largest.
    assert_eq!(at_once(0), 5);
    assert_eq!(at_once(256 << 10), 5);
    assert_eq!(at_once(512 << 10), 3);
    assert_eq!(at_once(1 << 20), 2);
    assert_eq!(at_once(16 << 20), 2);
}

/// Room held by a client that went quiet would keep every other import out.
#[tokio::test(start_paused = true)]
async fn a_file_that_stalls_gives_its_room_back() {
    let app = App::new();
    let stalled = || {
        let start = stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(b"{"))]);
        Body::from_stream(start.chain(stream::pending()))
    };
    let refused = import(&app, "", stalled()).await;
    let detail = refused.expect_problem(ExitCode::Busy).detail().to_owned();
    assert!(detail.contains("took too long to arrive"), "{detail}");
    // So is one that stalls while it is refused.
    let gate = app.state.imports();
    let _all = [gate.room().await.unwrap(), gate.room().await.unwrap()];
    let refused = import(&app, "", stalled()).await;
    refused.expect_problem(ExitCode::Busy);
}

// ---- The turn -------------------------------------------------------------------------------

/// Reading a file into tasks takes many times its size, whatever its format, so files take
/// turns.
#[tokio::test(start_paused = true)]
async fn one_file_is_read_into_tasks_at_a_time() {
    for (query, file) in FILES {
        let app = App::new();
        let gate = app.state.imports();
        let turn = gate.turn().await.unwrap();
        let refused = import(&app, query, file).await;
        let detail = refused.expect_problem(ExitCode::Busy).detail().to_owned();
        assert!(detail.contains("too many files to import"), "{detail}");
        assert_eq!(app.store.projects().await.unwrap(), []);
        // One that waits goes on when the turn comes free.
        let (reply, ()) = tokio::join!(import(&app, query, file), async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            drop(turn);
        });
        reply.expect(StatusCode::OK);
        assert!(gate.turn().now_or_never().is_some());
        assert!(has_room(gate));
    }
}

/// Files that are refused together are taken from their clients a few at a time: the kernel
/// keeps several MiB of each one being read, which count as `musterd`'s memory. Another is
/// answered without being read.
#[tokio::test(start_paused = true)]
async fn refused_files_are_taken_a_few_at_a_time() {
    let app = App::new();
    let gate = app.state.imports();
    let _all = [gate.room().await.unwrap(), gate.room().await.unwrap()];
    let read = Arc::new(AtomicUsize::new(0));
    let stalled = || {
        let read = Arc::clone(&read);
        let start = stream::once(async move {
            read.fetch_add(1, Ordering::Relaxed);
            Ok::<_, std::io::Error>(Bytes::from_static(b"{"))
        });
        Body::from_stream(start.chain(stream::pending()))
    };
    let asked = (0..10).map(|_| import(&app, "", stalled()));
    let mut answers = Box::pin(futures_util::future::join_all(asked));
    let early = tokio::time::timeout(Duration::from_secs(9), &mut answers).await;
    assert!(early.is_err());
    assert_eq!(read.load(Ordering::Relaxed), 4);
    for refused in answers.await {
        refused.expect_problem(ExitCode::Busy);
    }
    assert_eq!(read.load(Ordering::Relaxed), 4);
}
