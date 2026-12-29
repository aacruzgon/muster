//! What bounds the memory of all writes but imports: the room their bodies share, large ones
//! apart from small ones.

use std::pin::Pin;
use std::sync::atomic::AtomicUsize;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Bytes, HttpBody};
use futures_util::future::join_all;
use futures_util::{FutureExt as _, StreamExt as _, stream};
use hyper::body::{Frame, SizeHint};
use tokio::time::Instant;

use super::*;
use crate::notifier::tests::Hooked;
use crate::routes::bodies::SMALL;

const MIB: usize = 1 << 20;

/// A new task whose request is `bytes` long.
fn task_of(bytes: usize) -> Vec<u8> {
    let task = |body: &str| json!({"project": "uwb", "title": "t", "body": body}).to_string();
    let around = task("").len();
    task(&"a".repeat(bytes - around)).into_bytes()
}

/// A body that says how long it is, and counts the chunks read of it.
struct Counted {
    sent: http_body_util::Full<Bytes>,
    read: Arc<AtomicUsize>,
}

impl HttpBody for Counted {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let frame = Pin::new(&mut self.sent).poll_frame(cx);
        if matches!(frame, Poll::Ready(Some(_))) {
            self.read.fetch_add(1, Ordering::Relaxed);
        }
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.sent.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.sent.size_hint()
    }
}

/// `bytes` as a body, and how many of its chunks were read.
fn counted(bytes: Vec<u8>) -> (Body, Arc<AtomicUsize>) {
    let read = Arc::new(AtomicUsize::new(0));
    let sent = http_body_util::Full::new(Bytes::from(bytes));
    let read_too = Arc::clone(&read);
    (Body::new(Counted { sent, read }), read_too)
}

/// A body that starts and never ends, and doesn't say how long it is.
fn stalled(read: &Arc<AtomicUsize>) -> Body {
    let read = Arc::clone(read);
    let start = stream::once(async move {
        read.fetch_add(1, Ordering::Relaxed);
        Ok::<_, std::io::Error>(Bytes::from_static(b"{"))
    });
    Body::from_stream(start.chain(stream::pending()))
}

/// A body that says it is `bytes` long, and never comes.
struct Silent(u64);

impl HttpBody for Silent {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        Poll::Pending
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.0)
    }
}

fn create(app: &App) -> Req {
    Req::new(Method::Post, "/tasks").key(&app.fresh_key())
}

/// A server with a project, and the bytes of large and of small bodies there is room for while
/// it stores a task.
async fn looking() -> (App, Arc<Mutex<Vec<(usize, usize)>>>) {
    let mut app = App::new();
    app.project().await;
    let store = Arc::new(Hooked::new(Arc::clone(&app.store)));
    let clock = app.clock.clone();
    let state =
        AppState::new(Arc::clone(&store), config()).with_clock(Arc::new(move || clock.now()));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (gate, look) = (state.clone(), Arc::clone(&seen));
    *store.during_create.lock().unwrap() = Some(Box::new(move || {
        look.lock().unwrap().push(gate.writes().free());
    }));
    app.routes = router(state, auth(&config()));
    (app, seen)
}

/// The store holds a write's body until its transaction ends, so the room is held as long: as
/// much as the body takes once decompressed, whatever its client said.
#[tokio::test]
async fn a_write_keeps_room_for_its_body_until_it_is_stored() {
    let (app, seen) = looking().await;
    let (small, large) = (128 * SMALL, 16 * MIB);
    let zstd = |bytes: &[u8]| zstd::bulk::compress(bytes, 0).unwrap();
    let at_cap = task_of(4 * MIB);
    let unsized_body = |bytes: Vec<u8>| {
        let chunks = stream::iter([Ok::<_, std::io::Error>(Bytes::from(bytes))]);
        Body::from_stream(chunks)
    };
    // What is sent, whether it is compressed, and the room it takes: small, then large.
    for (body, coded, takes) in [
        (task_of(300).into(), false, (300, 0)),
        (task_of(SMALL).into(), false, (SMALL, 0)),
        (task_of(SMALL + 1).into(), false, (0, SMALL + 1)),
        (at_cap.clone().into(), false, (0, 4 * MIB)),
        (unsized_body(task_of(300)), false, (0, 300)),
        (zstd(&task_of(SMALL)).into(), true, (SMALL, 0)),
        (unsized_body(zstd(&task_of(MIB))), true, (0, MIB)),
        // A few hundred bytes that hold 1 MiB, or 4.
        (zstd(&task_of(MIB)).into(), true, (0, MIB)),
        (zstd(&at_cap).into(), true, (0, 4 * MIB)),
    ] {
        let mut request = create(&app);
        if coded {
            request = request.header("content-encoding", "zstd");
        }
        app.send_body(request, body)
            .await
            .expect(StatusCode::CREATED);
        let free = seen.lock().unwrap().pop().unwrap();
        assert_eq!((small - free.0, large - free.1), takes);
    }
    assert_eq!(app.state.writes().free(), (small, large));
}

/// Four of the largest bodies are all that `musterd` holds. Another's stays with its client,
/// and if no room comes free it is taken and dropped, so the client reads the answer.
#[tokio::test(start_paused = true)]
async fn a_large_write_without_room_is_answered_busy_and_its_body_not_kept() {
    let app = App::new();
    app.project().await;
    let all = app.state.writes();
    let held = all.fill().await;
    let (body, read) = counted(task_of(MIB));
    let asked = Instant::now();
    let mut answer = Box::pin(app.send_body(create(&app), body));
    assert!((&mut answer).now_or_never().is_none());
    assert_eq!(read.load(Ordering::Relaxed), 0, "read before it had room");
    let refused = answer.await;
    let problem = refused.expect_problem(ExitCode::Busy);
    assert!(
        problem.detail().contains("too many large writes"),
        "{problem:?}"
    );
    assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(refused.headers[header::RETRY_AFTER], "1");
    assert_eq!(asked.elapsed().as_secs(), 1);
    assert_eq!(read.load(Ordering::Relaxed), 1, "the client is cut off");
    app.get("/tasks/uwb-1")
        .await
        .expect_problem(ExitCode::NotFound);

    // Small writes have room of their own, compressed or not, so a lease can be renewed.
    let task = app.task("small").await;
    app.claim("mac:w1", &task).await;
    let coded = zstd::bulk::compress(&task_of(SMALL), 0).unwrap();
    let request = create(&app).header("content-encoding", "zstd").bytes(coded);
    app.send(request).await.expect(StatusCode::CREATED);
    // One that holds more than it seems to waits with the large.
    let coded = zstd::bulk::compress(&task_of(MIB), 0).unwrap();
    let request = create(&app).header("content-encoding", "zstd").bytes(coded);
    app.send(request).await.expect_problem(ExitCode::Busy);

    // A write that waits goes on when room comes free.
    let request = create(&app).bytes(task_of(MIB));
    let (reply, ()) = tokio::join!(app.send(request), async {
        tokio::time::sleep(Duration::from_millis(900)).await;
        drop(held);
    });
    reply.expect(StatusCode::CREATED);
}

/// Every write takes its room, whatever its route.
#[tokio::test(start_paused = true)]
async fn every_write_waits_for_room() {
    let app = App::new();
    let _held = app.state.writes().fill().await;
    let writes = muster_api::OPERATIONS
        .iter()
        .filter(|op| op.method != Method::Get && op.id != "importTasks");
    let mut asked = 0;
    for op in writes {
        let path = op
            .path
            .replace(
                "/tasks/{id}/links/{kind}/{to}",
                "/tasks/uwb-1/links/blocks/uwb-2",
            )
            .replace("{id}", "uwb-1")
            .replace("{key}", "uwb")
            .replace("{step}", "build")
            .replace("{name}", "pr")
            .replace("{n}", "1");
        let request = Req::new(op.method, &path).key(&app.fresh_key());
        let reply = app.send(request.bytes(vec![b' '; MIB])).await;
        let detail = reply.expect_problem(ExitCode::Busy).detail().to_owned();
        assert!(
            detail.contains("too many large writes"),
            "{}: {detail}",
            op.id
        );
        asked += 1;
    }
    assert!(asked > 20, "{asked}");
}

/// Room held by a client that went quiet would keep other writes out.
#[tokio::test(start_paused = true)]
async fn a_body_that_stalls_gives_its_room_back() {
    let app = App::new();
    app.project().await;
    let read = Arc::new(AtomicUsize::new(0));
    let asked = Instant::now();
    let refused = app.send_body(create(&app), stalled(&read)).await;
    let detail = refused.expect_problem(ExitCode::Busy).detail().to_owned();
    assert!(detail.contains("took too long to arrive"), "{detail}");
    assert_eq!(asked.elapsed().as_secs(), 10);
    assert_eq!(app.state.writes().free(), (128 * SMALL, 16 * MIB));

    // Small or large, compressed or not. A large compressed one may hold 4 MiB.
    for (bytes, coding, takes) in [
        (300, "identity", (300, 0)),
        (300, "zstd", (SMALL, 0)),
        (100_000, "identity", (0, 100_000)),
        (100_000, "zstd", (0, 4 * MIB)),
    ] {
        let request = create(&app).header("content-encoding", coding);
        let asked = Instant::now();
        let mut answer = Box::pin(app.send_body(request, Body::new(Silent(bytes))));
        assert!((&mut answer).now_or_never().is_none());
        let free = app.state.writes().free();
        assert_eq!((128 * SMALL - free.0, 16 * MIB - free.1), takes);
        answer.await.expect_problem(ExitCode::Busy);
        assert_eq!(asked.elapsed().as_secs(), 10);
        assert_eq!(app.state.writes().free(), (128 * SMALL, 16 * MIB));
    }
}

/// Text that is large, but small as the CLI sends it, waits with the large writes, and keeps no
/// claim waiting meanwhile.
#[tokio::test(start_paused = true)]
async fn compressed_writes_that_wait_keep_no_small_one_waiting() {
    let app = App::new();
    app.project().await;
    let task = app.task("small").await;
    let _held = app.state.writes().fill().await;
    // Hex, which compresses to half: nearly 64 KiB.
    let mut n = 1_u64;
    let text: String = (0..7_500)
        .map(|_| {
            n = n
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            format!("{:016x}", n ^ (n >> 29))
        })
        .collect::<Vec<_>>()
        .concat();
    let body = json!({"project": "uwb", "title": "t", "body": text}).to_string();
    let coded = zstd::bulk::compress(body.as_bytes(), 0).unwrap();
    assert!((60_000..=SMALL).contains(&coded.len()), "{}", coded.len());
    let waiting = join_all((0..128).map(|_| {
        let request = create(&app).header("content-encoding", "zstd");
        app.send(request.bytes(coded.clone()))
    }));
    let claim = async {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let asked = Instant::now();
        app.claim("mac:w1", &task).await;
        asked.elapsed()
    };
    let (refused, waited) = tokio::join!(waiting, claim);
    assert!(waited.is_zero(), "the claim waited {waited:?}");
    for refused in refused {
        refused.expect_problem(ExitCode::Busy);
    }
}

/// A small write waits only for small ones, and isn't told that large ones are in its way.
#[tokio::test(start_paused = true)]
async fn a_small_write_without_room_is_told_so() {
    let app = App::new();
    let _held = app.state.writes().fill_small().await;
    let task = json!({"project": "uwb", "title": "t"});
    let refused = app.post("/tasks", &task).await;
    let detail = refused.expect_problem(ExitCode::Busy).detail().to_owned();
    assert_eq!(detail, "too many writes at once: try again");
}

/// The CLI gives an attempt 2.5 s, so a refused body with no turn is answered within it.
#[tokio::test(start_paused = true)]
async fn a_refused_body_without_a_turn_is_answered_in_time_for_the_cli() {
    let app = App::new();
    let writes = app.state.writes();
    let (_held, _turns) = (writes.fill().await, writes.take_discards().await);
    let asked = Instant::now();
    let (body, read) = counted(task_of(MIB));
    let refused = app.send_body(create(&app), body).await;
    refused.expect_problem(ExitCode::Busy);
    assert_eq!(asked.elapsed().as_secs(), 2);
    assert_eq!(read.load(Ordering::Relaxed), 0);
}

/// Bodies that are refused together are taken from their clients a few at a time: the kernel
/// keeps up to several MiB of each one being read, which count as `musterd`'s memory. Another
/// is answered without being read. So are those of a CLI that is too old.
#[tokio::test(start_paused = true)]
async fn refused_bodies_are_taken_a_few_at_a_time() {
    for (cli, code) in [
        ("0.2.0", ExitCode::Busy),
        ("0.1.0", ExitCode::VersionMismatch),
    ] {
        let app = App::new();
        let _held = app.state.writes().fill().await;
        let read = Arc::new(AtomicUsize::new(0));
        let asked = (0..10).map(|_| {
            let request = create(&app).header("muster-cli-version", cli);
            app.send_body(request, stalled(&read))
        });
        let since = Instant::now();
        for refused in join_all(asked).await {
            refused.expect_problem(code);
        }
        // The four stalled ones are given up on last, after the others' wait for a turn.
        let room = u64::from(code == ExitCode::Busy);
        assert_eq!(since.elapsed().as_secs(), room + 10);
        assert_eq!(read.load(Ordering::Relaxed), 4);
        // A small one needs no turn.
        let _turns = app.state.writes().take_discards().await;
        let (body, read) = counted(task_of(300));
        let asked = Instant::now();
        let request = create(&app).header("muster-cli-version", "0.1.0");
        let refused = app.send_body(request, body).await;
        refused.expect_problem(ExitCode::VersionMismatch);
        assert_eq!(read.load(Ordering::Relaxed), 1);
        assert!(asked.elapsed().is_zero());
    }
}
