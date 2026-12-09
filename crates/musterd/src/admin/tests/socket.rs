//! The admin socket: its permissions, who it refuses and what it refuses, and how it comes
//! and goes.

use std::fs::Permissions;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixListener as StdUnixListener;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use jiff::Timestamp;
use muster_core::ExitCode;
use muster_testkit::mem::{MemClock, MemStore};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::time::timeout;

use super::{Rig, mode, wait_until_it_answers};
use crate::admin::env::Env;
use crate::admin::error::AdminError;
use crate::admin::socket::{self, MAX_REQUEST, Probe, Reply, Request, SocketError};
use crate::admin::{Admin, AdminSocket, TokenCommand, serve_socket_in};
use crate::auth::MachineTokens;
use crate::{AppState, ClockState};

const EXPIRE: Admin = Admin::ExpireAll { direct: false };

fn state(rig: &Rig) -> AppState<MemStore> {
    let store = MemStore::new(MemClock::new(Timestamp::now()));
    AppState::new(Arc::new(store), rig.loaded())
}

fn tokens() -> Arc<MachineTokens> {
    Arc::new(MachineTokens::default())
}

/// A task serving the socket at the rig's path.
fn serving(rig: &Rig) -> tokio::task::JoinHandle<Result<(), SocketError>> {
    let (path, state) = (rig.socket(), state(rig));
    tokio::spawn(async move { socket::serve(&path, state, tokens()).await })
}

/// Sends `bytes`, closes the sending half, and returns all that comes back.
async fn raw(path: &Path, bytes: &[u8]) -> Vec<u8> {
    let mut stream = UnixStream::connect(path).await.unwrap();
    stream.write_all(bytes).await.unwrap();
    stream.shutdown().await.ok();
    let mut answer = Vec::new();
    timeout(Duration::from_secs(20), stream.read_to_end(&mut answer))
        .await
        .unwrap()
        .ok();
    answer
}

#[tokio::test]
async fn the_socket_is_mode_600_in_a_directory_of_mode_700() {
    let rig = Rig::new("127.0.0.1:1");
    let path = rig.socket();
    assert_eq!(
        path,
        rig.dir.path().join("run/musterd/admin.sock"),
        "{}",
        path.display()
    );
    // A directory left open to others is closed.
    let directory = path.parent().unwrap();
    std::fs::create_dir_all(directory).unwrap();
    std::fs::set_permissions(directory, Permissions::from_mode(0o755)).unwrap();
    let served = rig.serve(state(&rig), tokens()).await;
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(directory), 0o700);
    assert!(std::fs::metadata(&path).unwrap().file_type().is_socket());
    served.stop().await;
    // A stopped server takes its socket with it.
    assert!(!path.exists());
}

#[tokio::test]
async fn a_socket_nothing_listens_on_is_replaced() {
    let rig = Rig::new("127.0.0.1:1");
    rig.stale_socket().await;
    assert!(rig.socket().exists());
    let _served = rig.serve(state(&rig), tokens()).await;
    assert_eq!(mode(&rig.socket()), 0o600);
    rig.run(EXPIRE).await.ok();
}

#[tokio::test]
async fn a_file_that_isnt_a_socket_is_left_alone() {
    let rig = Rig::new("127.0.0.1:1");
    let path = rig.socket();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "not a socket").unwrap();
    let probe_error = socket::probe(&path).await.unwrap_err();
    assert!(
        matches!(probe_error, SocketError::NotASocket(_)),
        "{probe_error}"
    );
    let error = socket::serve(&path, state(&rig), tokens())
        .await
        .unwrap_err();
    assert!(matches!(error, SocketError::NotASocket(_)), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "not a socket");

    // A directory and a symlink are refused the same way before connecting.
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(matches!(
        socket::probe(&path).await,
        Err(SocketError::NotASocket(_))
    ));
    std::fs::remove_dir(&path).unwrap();
    std::os::unix::fs::symlink(rig.dir.path(), &path).unwrap();
    assert!(matches!(
        socket::probe(&path).await,
        Err(SocketError::NotASocket(_))
    ));
    assert!(path.is_symlink());
}

#[tokio::test]
async fn a_live_servers_socket_is_waited_for_and_never_taken() {
    let rig = Rig::new("127.0.0.1:1");
    let path = rig.socket();
    // The first server's clock is behind its feed, so its answers can be told apart.
    let behind = state(&rig);
    behind.vitals().set_clock(ClockState::BehindFeed);
    let first = rig.serve(behind, tokens()).await;
    let second = serving(&rig);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!second.is_finished());
    // The first still answers on its own socket.
    let error = rig.run(EXPIRE).await.err();
    assert!(
        matches!(
            error,
            AdminError::Refused {
                code: ExitCode::Busy,
                ..
            }
        ),
        "{error}"
    );
    first.stop().await;
    // The second takes over once the first is gone.
    wait_until_it_answers(&path).await;
    rig.run(EXPIRE).await.ok();
    second.abort();
}

#[tokio::test]
async fn a_stopping_server_leaves_a_socket_that_replaced_its_own() {
    let rig = Rig::new("127.0.0.1:1");
    let served = rig.serve(state(&rig), tokens()).await;
    std::fs::remove_file(rig.socket()).unwrap();
    let _other = rig.fake_socket();
    served.stop().await;
    assert!(rig.socket().exists());
    assert_eq!(socket::probe(&rig.socket()).await.unwrap(), Probe::Answers);
}

#[tokio::test]
async fn a_request_that_isnt_one_is_refused() {
    let rig = Rig::new("127.0.0.1:1");
    let _served = rig.serve(state(&rig), tokens()).await;
    let long = vec![b'a'; usize::try_from(MAX_REQUEST).unwrap() + 100];
    for request in [
        &b"hello\n"[..],
        b"{\"command\":\"shutdown\"}\n",
        b"{\"command\":\"expire_all\",\"now\":\"2030-01-01T00:00:00Z\"}\n",
        b"{\"command\":\"rotate_token\"}\n",
        b"{\"command\":\"rotate_token\",\"machine\":\"Mac Book\"}\n",
        // No newline: the request never ended.
        b"{\"command\":\"expire_all\"}",
        &long,
    ] {
        let answer = raw(&rig.socket(), request).await;
        let reply: Reply = serde_json::from_slice(&answer)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(request)));
        assert!(
            matches!(
                reply,
                Reply::Failed {
                    code: ExitCode::BadInput,
                    ..
                }
            ),
            "{reply:?}"
        );
    }
    // A connection that sends nothing, as a probe does, gets nothing; and the server
    // goes on serving.
    assert_eq!(raw(&rig.socket(), b"").await, Vec::<u8>::new());
    rig.run(EXPIRE).await.ok();
    // No rotation happened: the token file was never written.
    assert!(!rig.loaded().machine_tokens.exists());
}

#[tokio::test]
async fn a_client_that_says_nothing_doesnt_hold_the_socket() {
    let rig = Rig::new("127.0.0.1:1");
    let _served = rig.serve(state(&rig), tokens()).await;
    let silent = UnixStream::connect(rig.socket()).await.unwrap();
    let started = Instant::now();
    timeout(Duration::from_secs(20), rig.run(EXPIRE))
        .await
        .unwrap()
        .ok();
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "{:?}",
        started.elapsed()
    );
    drop(silent);
}

/// A socket whose server answers every connection with `answer`.
fn answering(rig: &Rig, answer: &'static [u8]) -> std::thread::JoinHandle<()> {
    let listener: StdUnixListener = rig.fake_socket();
    std::thread::spawn(move || {
        use std::io::{BufRead, Write};
        let (stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        std::io::BufReader::new(&stream)
            .read_line(&mut line)
            .unwrap();
        (&stream).write_all(answer).unwrap();
    })
}

/// Whether an error is the one a case expects.
type Expected = fn(&SocketError) -> bool;

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_that_cant_be_used_fails_the_command() {
    let cases: [(&[u8], Expected); 4] = [
        (b"", |e| matches!(e, SocketError::NoReply)),
        (b"{\"expired\":{\"claims\":[]}}", |e| {
            matches!(e, SocketError::NoReply)
        }),
        (b"nonsense\n", |e| matches!(e, SocketError::Malformed(_))),
        // A token, in answer to `expire-all`.
        (b"{\"rotated\":{\"token\":\"abc\"}}\n", |e| {
            matches!(e, SocketError::Mismatched)
        }),
    ];
    for (answer, expected) in cases {
        let rig = Rig::new("127.0.0.1:1");
        let server = answering(&rig, answer);
        let error = rig.run(EXPIRE).await.err();
        server.join().unwrap();
        let AdminError::Socket(socket) = &error else {
            panic!("{error}");
        };
        assert!(expected(socket), "{socket}");
    }
    // And claims, in answer to `token rotate`.
    let rig = Rig::new("127.0.0.1:1");
    let server = answering(&rig, b"{\"expired\":{\"claims\":[]}}\n");
    let rotate = Admin::Token(TokenCommand::Rotate {
        machine: "mac".parse().unwrap(),
    });
    let ran = rig.run(rotate).await;
    server.join().unwrap();
    assert_eq!(ran.out, "");
    assert!(
        matches!(ran.result, Err(AdminError::Socket(SocketError::Mismatched))),
        "{:?}",
        ran.result
    );
}

#[tokio::test]
async fn the_commands_say_when_musterd_isnt_running() {
    let rig = Rig::new("127.0.0.1:1");
    let rotate = || {
        Admin::Token(TokenCommand::Rotate {
            machine: "mac".parse().unwrap(),
        })
    };
    // No socket, then a stale one.
    for stale in [false, true] {
        if stale {
            rig.stale_socket().await;
        }
        for command in [EXPIRE, rotate()] {
            let ran = rig.run(command).await;
            assert_eq!(ran.out, "");
            let error = ran.err();
            assert!(
                matches!(error, AdminError::Socket(SocketError::NotRunning { .. })),
                "{error}"
            );
            assert_eq!(error.exit_code(), ExitCode::Unreachable);
        }
    }
}

#[tokio::test]
async fn a_socket_that_cant_be_probed_counts_as_neither() {
    let rig = Rig::new("127.0.0.1:1");
    let listener = rig.fake_socket();
    let directory = rig.socket().parent().unwrap().to_owned();
    std::fs::set_permissions(&directory, Permissions::from_mode(0o000)).unwrap();
    // Root passes every permission check, so there is nothing to see as root.
    let blocked = std::fs::metadata(rig.socket()).is_err();
    let ran = rig.run(Admin::ExpireAll { direct: true }).await;
    std::fs::set_permissions(&directory, Permissions::from_mode(0o700)).unwrap();
    drop(listener);
    if blocked {
        // Not "stopped": the command is refused rather than run beside a server.
        let error = ran.result.unwrap_err();
        assert!(
            matches!(error, AdminError::Socket(SocketError::Unknown { .. })),
            "{error}"
        );
    }
}

#[tokio::test]
async fn without_a_runtime_directory_musterd_serves_no_socket_and_keeps_running() {
    let rig = Rig::new("127.0.0.1:1");
    let env = Env {
        runtime_dir: None,
        ..rig.env.clone()
    };
    let waited = timeout(
        Duration::from_millis(200),
        serve_socket_in(&env, state(&rig), tokens()),
    )
    .await;
    assert!(waited.is_err(), "{waited:?}");
    assert!(!rig.dir.path().join("run").exists());

    // With one, it serves there until dropped.
    let (env, state) = (rig.env.clone(), state(&rig));
    let task = tokio::spawn(async move { serve_socket_in(&env, state, tokens()).await });
    wait_until_it_answers(&rig.socket()).await;
    task.abort();
}

#[test]
fn a_request_and_a_reply_have_one_spelling_each() {
    let rotate = Request::RotateToken {
        machine: "mac".parse().unwrap(),
    };
    assert_eq!(
        serde_json::to_string(&rotate).unwrap(),
        r#"{"command":"rotate_token","machine":"mac"}"#
    );
    assert_eq!(
        serde_json::to_string(&Request::ExpireAll {}).unwrap(),
        r#"{"command":"expire_all"}"#
    );
    let failed = Reply::Failed {
        code: ExitCode::Busy,
        message: "later".to_owned(),
    };
    assert_eq!(
        serde_json::to_string(&failed).unwrap(),
        r#"{"failed":{"code":5,"message":"later"}}"#
    );
}

#[tokio::test]
async fn a_starting_socket_refuses_migrate_and_answers_starting_until_ready() {
    let rig = Rig::new("127.0.0.1:1");
    let path = rig.socket();
    let mut admin = AdminSocket::bind_in(&rig.env).await.unwrap();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let state = state(&rig);
    let tokens = tokens();
    let task = tokio::spawn(async move {
        tokio::select! {
            _ = ready_rx => {}
            never = admin.serve_starting() => match never {},
        }
        admin.serve(state, tokens).await
    });
    wait_until_it_answers(&path).await;

    // Commands that require musterd stopped see it as running (exit 1).
    for command in [Admin::Migrate, Admin::ExpireAll { direct: true }] {
        let error = rig.run(command).await.err();
        assert!(
            matches!(&error, AdminError::MusterdRunning { socket } if *socket == path),
            "{error}"
        );
        assert_eq!(error.exit_code(), ExitCode::BadInput);
        assert!(
            error.to_string().contains("stop `musterd` first"),
            "{error}"
        );
    }

    // Socket commands are answered "starting" (exit 6) without mutating tokens.
    let rotate = Admin::Token(TokenCommand::Rotate {
        machine: "mac".parse().unwrap(),
    });
    for command in [EXPIRE, rotate] {
        let ran = rig.run(command).await;
        assert_eq!(ran.out, "");
        let error = ran.err();
        assert!(
            matches!(
                &error,
                AdminError::Refused {
                    code: ExitCode::Unreachable,
                    message,
                } if message.contains("starting")
            ),
            "{error}"
        );
        assert_eq!(error.exit_code(), ExitCode::Unreachable);
    }
    assert!(!rig.loaded().machine_tokens.exists());

    // Malformed requests are still refused with exit 1; empty probes get no reply.
    let bad = raw(&path, b"hello\n").await;
    let reply: Reply = serde_json::from_slice(&bad).unwrap();
    assert!(
        matches!(
            reply,
            Reply::Failed {
                code: ExitCode::BadInput,
                ..
            }
        ),
        "{reply:?}"
    );
    assert_eq!(raw(&path, b"").await, Vec::<u8>::new());

    // Transition to ready on the same listener with no gap.
    ready_tx.send(()).unwrap();
    tokio::task::yield_now().await;
    rig.run(EXPIRE).await.ok();
    let rotated = rig
        .run(Admin::Token(TokenCommand::Rotate {
            machine: "mac".parse().unwrap(),
        }))
        .await
        .ok();
    assert_eq!(rotated.strip_suffix('\n').unwrap().len(), 64);
    assert!(rig.loaded().machine_tokens.exists());

    task.abort();
    let _ = task.await;
    assert!(!path.exists());
}

#[tokio::test]
async fn a_starting_socket_replaces_a_stale_socket_and_never_takes_a_live_one() {
    let rig = Rig::new("127.0.0.1:1");
    let path = rig.socket();
    // Stale socket is replaced at bind time.
    rig.stale_socket().await;
    assert!(path.exists());
    let mut first = AdminSocket::bind_in(&rig.env).await.unwrap();
    assert_eq!(mode(&path), 0o600);
    let first_task = tokio::spawn(async move {
        let _ = first.serve_starting().await;
    });

    // A second server starting while the first is still starting waits and never takes it.
    let env2 = rig.env.clone();
    let second_bind = tokio::spawn(async move { AdminSocket::bind_in(&env2).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!second_bind.is_finished());
    let error = rig.run(EXPIRE).await.err();
    assert_eq!(error.exit_code(), ExitCode::Unreachable, "{error}");

    // Once the first stops, the second finishes binding and takes over.
    first_task.abort();
    let _ = first_task.await;
    let second = timeout(Duration::from_secs(5), second_bind)
        .await
        .expect("second binds once first stops")
        .unwrap()
        .unwrap();
    let second_state = state(&rig);
    let second_task = tokio::spawn(async move { second.serve(second_state, tokens()).await });
    wait_until_it_answers(&path).await;
    rig.run(EXPIRE).await.ok();
    second_task.abort();
    let _ = second_task.await;
}

#[tokio::test]
async fn a_listener_closing_mid_connect_is_still_seen_as_answering_and_claim_recovers() {
    use std::future::Future;
    use std::task::{Context, Waker};

    let rig = Rig::new("127.0.0.1:1");
    let path = rig.socket();
    let mut cx = Context::from_waker(Waker::noop());

    // 0. The stimulus arrives: on Linux, a connect queued on a listener that then closes fails
    //    with `ECONNRESET`. macOS completes the connect instead, so there the steps below
    //    only cover the accepted path.
    #[cfg(target_os = "linux")]
    {
        let listener = rig.fake_socket();
        let mut connecting = std::pin::pin!(UnixStream::connect(&path));
        assert!(connecting.as_mut().poll(&mut cx).is_pending());
        drop(listener);
        let error = connecting.await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset, "{error}");
        std::fs::remove_file(&path).unwrap();
    }

    // 1. `probe` treats a peer reset mid-connect (listener closed before accepting a queued
    //    connection) as answering, never `Unknown`: `migrate` still refuses with "stop
    //    `musterd` first" and `claim` waits.
    let listener = rig.fake_socket();
    let mut probing = std::pin::pin!(socket::probe(&path));
    assert!(probing.as_mut().poll(&mut cx).is_pending());
    drop(listener);
    assert_eq!(probing.await.unwrap(), Probe::Answers);

    // 2. `bind` (`claim`) waits past a reset probe and takes over once the old listener is
    //    gone, instead of aborting startup with `SocketError::Unknown`.
    std::fs::remove_file(&path).unwrap();
    let listener = rig.fake_socket();
    let mut binding = std::pin::pin!(socket::bind(&path));
    assert!(binding.as_mut().poll(&mut cx).is_pending());
    drop(listener);
    let bound = timeout(Duration::from_secs(5), binding)
        .await
        .expect("bind retries after a reset probe")
        .unwrap();
    drop(bound);

    // 3. `ask` treats a peer reset mid-connect as unreachable (exit 6), not bad input
    //    (exit 1).
    let listener = rig.fake_socket();
    let mut asking = std::pin::pin!(socket::ask(&path, &Request::ExpireAll {}));
    assert!(asking.as_mut().poll(&mut cx).is_pending());
    drop(listener);
    let error = asking.await.unwrap_err();
    assert_eq!(error.exit_code(), ExitCode::Unreachable, "{error}");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn probe_counts_a_full_backlog_as_answering() {
    let rig = Rig::new("127.0.0.1:1");
    let path = rig.socket();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let listener =
        socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).unwrap();
    let addr = socket2::SockAddr::unix(&path).unwrap();
    listener.bind(&addr).unwrap();
    listener.listen(1).unwrap();

    // Fill the accept queue without accepting, as a hung server's backlog fills up.
    let mut held = Vec::new();
    loop {
        let client =
            socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).unwrap();
        client.set_nonblocking(true).unwrap();
        match client.connect(&addr) {
            Ok(()) => held.push(client),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(err) => panic!("unexpected connect error while filling backlog: {err}"),
        }
        assert!(held.len() < 1024, "backlog never filled");
    }

    assert_eq!(socket::probe(&path).await.unwrap(), Probe::Answers);
    let error = socket::ask(&path, &Request::ExpireAll {})
        .await
        .unwrap_err();
    assert_eq!(error.exit_code(), ExitCode::Unreachable, "{error}");
    drop(held);
    drop(listener);
}
