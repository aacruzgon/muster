//! A stop and the requests that would outlast it (GitHub #216), over real sockets: a
//! stream ended by a stop resumes from its `Last-Event-ID` with no gap, the API's own
//! listeners (TCP and the local socket) end their streams on a stop, and a stream that
//! opens after the stop ends at once.

use std::collections::BTreeSet;

use muster_core::{Priority, TaskKind, Title};

use crate::notifier::PAGE;
use muster_store::{RequestHash, StoredResponse};
use muster_testkit::mem::{MemClock, MemStore};

use super::*;

fn stored<T: core::fmt::Debug>(t: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "text/plain".into(),
        body: format!("{t:?}").into_bytes(),
    }
}

fn write_ctx(clock: &MemClock, n: u64) -> WriteContext {
    clock.advance(jiff::SignedDuration::from_millis(1)).unwrap();
    let mut hash = [0_u8; 32];
    hash[..8].copy_from_slice(&n.to_be_bytes());
    WriteContext {
        agent: "mac:orch".parse().unwrap(),
        idempotency: format!("key-{n}").parse().unwrap(),
        request_hash: RequestHash(hash),
        now: clock.now(),
    }
}

/// A store with a project and `tasks` tasks, and every cursor of its feed, in order.
async fn a_feed(tasks: u64) -> (Arc<MemStore>, Vec<String>) {
    let clock = MemClock::new("2026-12-10T12:00:00Z".parse().unwrap());
    let mem = Arc::new(MemStore::new(clock.clone()));
    let _ = mem
        .create_project(
            &write_ctx(&clock, 0),
            "uwb".parse().unwrap(),
            "uwb".parse().unwrap(),
            &stored,
        )
        .await
        .unwrap();
    for n in 1..=tasks {
        let new = NewTask {
            project: "uwb".parse().unwrap(),
            title: Title::new("a task").unwrap(),
            body: String::new(),
            kind: TaskKind::Task,
            priority: Priority::DEFAULT,
            labels: BTreeSet::new(),
            acceptance: Vec::new(),
            files: Vec::new(),
            blocks: Vec::new(),
            parent: None,
        };
        let _ = mem
            .create_task(&write_ctx(&clock, n), new, &stored)
            .await
            .unwrap();
    }
    // The feed a page at a time, as a store answers at most so many sets at once.
    let mut cursors = Vec::new();
    let mut since = Versionstamp::ZERO;
    loop {
        let page = mem.changes_since(since, PAGE).await.unwrap();
        let Some(last) = page.last().map(|set| set.versionstamp) else {
            break;
        };
        for set in &page {
            for index in 0..set.entries.len() {
                let cursor = crate::stream::Cursor {
                    stamp: set.versionstamp,
                    index,
                };
                cursors.push(cursor.text());
            }
        }
        since = last.next().unwrap();
    }
    (mem, cursors)
}

/// Serves `state` on a loopback port with a token check, until the sender is used.
async fn served<S: Store + 'static>(
    state: AppState<S>,
) -> (
    SocketAddr,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<io::Result<()>>,
) {
    let listener = bind_listener(loopback(0), Retry::Never, FAST)
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let auth = Arc::new(Auth::for_config(
        FixedPeers::new(),
        &peer_check_config(&format!("peer_check = \"token\"\nbind = \"{addr}\"")),
        Arc::new(tokens()),
    ));
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(serve(listener, state, auth, async move {
        let _ = stopped.await;
    }));
    (addr, stop, server)
}

/// Opens `GET /v1/stream` on `io`, with `Last-Event-ID` if given, and answers its body.
async fn open_stream(
    io: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    last_event_id: Option<&str>,
) -> hyper::body::Incoming {
    use hyper_util::rt::TokioIo;

    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(io))
        .await
        .unwrap();
    tokio::spawn(connection);
    let mut request = hyper::Request::builder()
        .uri("/v1/stream")
        .header(hyper::header::HOST, "musterd");
    for (name, value) in AUTH_HEADERS {
        request = request.header(name, value);
    }
    if let Some(id) = last_event_id {
        request = request.header("last-event-id", id);
    }
    let request = request
        .body(http_body_util::Empty::<hyper::body::Bytes>::new())
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.into_body()
}

/// Reads `body`'s next data frame into `text`; false at its end.
async fn next_frame(body: &mut hyper::body::Incoming, text: &mut String) -> bool {
    loop {
        match body.frame().await {
            None => return false,
            Some(frame) => {
                if let Ok(data) = frame.expect("the stream isn't cut off").into_data() {
                    text.push_str(core::str::from_utf8(&data).unwrap());
                    return true;
                }
            }
        }
    }
}

/// The SSE `id`s in `text`, in order.
fn ids(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.strip_prefix("id:"))
        .map(|id| id.trim().to_owned())
        .collect()
}

/// A stream that a stop ends in the middle of a catch-up, while it reads its second page,
/// sends each event whole or not at all, and a client that reconnects with the last `id` it
/// got misses nothing: what the first stream sent is the feed's start, in order, and the
/// second sends the rest.
#[tokio::test]
async fn a_stream_a_stop_ends_resumes_from_its_last_event_id_with_no_gap() {
    let (mem, cursors) = a_feed(250).await;
    assert!(cursors.len() >= 250, "{}", cursors.len());

    // Each read of the feed takes 300 ms, so the stop comes while the second page is read.
    let slow = crate::notifier::tests::Hooked::new(Arc::clone(&mem));
    *slow
        .read_delay
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Duration::from_millis(300);
    let config = peer_check_config("peer_check = \"token\"\nbind = \"127.0.0.1:7070\"");
    let (addr, stop, server) = served(AppState::new(Arc::new(slow), config.clone())).await;
    let mut body = open_stream(
        tokio::net::TcpStream::connect(addr).await.unwrap(),
        Some("0.0"),
    )
    .await;
    let mut text = String::new();
    while !text.contains("\n\n") {
        assert!(next_frame(&mut body, &mut text).await, "the stream sends");
    }
    stop.send(()).unwrap();
    tokio::time::timeout(HANG, async {
        while next_frame(&mut body, &mut text).await {}
    })
    .await
    .expect("the stream ends when the server stops");
    tokio::time::timeout(HANG, server)
        .await
        .expect("the server stops with a stream open")
        .unwrap()
        .unwrap();
    assert!(text.ends_with("\n\n"), "a stop cut an event: {text:?}");
    let first = ids(&text);
    assert!(
        first.len() < cursors.len(),
        "the stop came after the whole catch-up, so it proves nothing"
    );
    assert_eq!(first, cursors[..first.len()], "the first stream has a gap");

    // Back up: the client resumes from the last id it got.
    let (addr, stop, server) = served(AppState::new(Arc::clone(&mem), config)).await;
    let last = first.last().expect("an event before the stop").clone();
    let mut body = open_stream(
        tokio::net::TcpStream::connect(addr).await.unwrap(),
        Some(&last),
    )
    .await;
    let mut text = String::new();
    let want: BTreeSet<&String> = cursors[first.len()..].iter().collect();
    tokio::time::timeout(HANG, async {
        loop {
            let got: BTreeSet<String> = ids(&text).into_iter().collect();
            if want.iter().all(|cursor| got.contains(*cursor)) {
                break;
            }
            assert!(next_frame(&mut body, &mut text).await, "the stream ended");
        }
    })
    .await
    .expect("the resumed stream sends everything after the last id");
    assert!(!ids(&text).contains(&last), "resent the last id it got");
    stop.send(()).unwrap();
    tokio::time::timeout(HANG, server)
        .await
        .expect("the server stops")
        .unwrap()
        .unwrap();
}

/// `musterd serve`'s own listeners, TCP and the local socket together, end their open
/// streams on the shutdown signal, so the server stops at once.
#[tokio::test]
async fn serve_api_ends_the_streams_on_both_listeners_when_it_stops() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let directory = temp.path().join("api");
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(&directory)
        .unwrap();
    let socket = directory.join("http.sock");
    let config = peer_check_config(&format!(
        "peer_check = \"local\"\nsocket = \"{}\"\nbind = \"127.0.0.1:0\"",
        socket.display()
    ));
    let auth = Arc::new(Auth::for_config(
        FixedPeers::new(),
        &config,
        Arc::new(tokens()),
    ));
    // Every read of the feed fails, so neither stream ends on its own.
    let state = AppState::new(Arc::new(StatusOnly::new(StatusIs::Ready(1))), config);
    // Both listen once it says where.
    let (addr, stop, server) = served_api(state, auth).await;
    // FORCING, to be reverted.
    assert_eq!(
        comes_for(addr).map(drop).map_err(|e| e.kind()),
        Err(io::ErrorKind::AddrInUse)
    );

    let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let unix = tokio::net::UnixStream::connect(&socket).await.unwrap();
    let bodies = [
        tokio::spawn(open_stream(tcp, None).await.collect()),
        tokio::spawn(open_stream(unix, None).await.collect()),
    ];
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(bodies.iter().all(|body| !body.is_finished()));

    stop.send(()).unwrap();
    tokio::time::timeout(HANG, server)
        .await
        .expect("the server stops with streams open")
        .unwrap()
        .unwrap();
    for body in bodies {
        tokio::time::timeout(HANG, body)
            .await
            .expect("the stream ends when the server stops")
            .unwrap()
            .expect("the stream ends cleanly, not cut off");
    }
}

/// A stream that opens after the stop was raised ends at once rather than wait for a
/// stop that has already happened.
#[tokio::test]
async fn a_stream_opened_after_the_stop_ends_at_once() {
    let state = AppState::new(
        Arc::new(StatusOnly::new(StatusIs::Ready(1))),
        peer_check_config("peer_check = \"token\"\nbind = \"127.0.0.1:7070\""),
    );
    state.stop();
    let (addr, stop, server) = served(state).await;
    let body = open_stream(tokio::net::TcpStream::connect(addr).await.unwrap(), None).await;
    tokio::time::timeout(HANG, body.collect())
        .await
        .expect("the stream ends at once")
        .expect("the stream ends cleanly");
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn forcing_old_serve_api_ends_the_streams_on_both_listeners_when_it_stops() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let directory = temp.path().join("api");
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(&directory)
        .unwrap();
    let socket = directory.join("http.sock");
    let port = std::net::TcpListener::bind(loopback(0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let addr = SocketAddr::from(loopback(port));
    let _other = comes_for(addr).expect("the freed port");
    let config = peer_check_config(&format!(
        "peer_check = \"local\"\nsocket = \"{}\"\nbind = \"{addr}\"",
        socket.display()
    ));
    let auth = Arc::new(Auth::for_config(
        FixedPeers::new(),
        &config,
        Arc::new(tokens()),
    ));
    // Every read of the feed fails, so neither stream ends on its own.
    let state = AppState::new(Arc::new(StatusOnly::new(StatusIs::Ready(1))), config);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(serve_api(state, auth, |_| (), async move {
        let _ = stopped.await;
    }));

    let (tcp, unix) = tokio::time::timeout(HANG, async {
        loop {
            if let (Ok(tcp), Ok(unix)) = (
                tokio::net::TcpStream::connect(addr).await,
                tokio::net::UnixStream::connect(&socket).await,
            ) {
                break (tcp, unix);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the server binds both: {server:?}"));
    let bodies = [
        tokio::spawn(open_stream(tcp, None).await.collect()),
        tokio::spawn(open_stream(unix, None).await.collect()),
    ];
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(bodies.iter().all(|body| !body.is_finished()));

    stop.send(()).unwrap();
    tokio::time::timeout(HANG, server)
        .await
        .expect("the server stops with streams open")
        .unwrap()
        .unwrap();
    for body in bodies {
        tokio::time::timeout(HANG, body)
            .await
            .expect("the stream ends when the server stops")
            .unwrap()
            .expect("the stream ends cleanly, not cut off");
    }
}
