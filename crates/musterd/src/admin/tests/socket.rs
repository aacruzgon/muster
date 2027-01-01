//! The admin socket: its permissions, who it refuses and what it refuses, and how it comes
//! and goes.

use std::fs::{self, File, Permissions, TryLockError};
use std::future::{Future, poll_fn};
use std::io::ErrorKind;
use std::num::NonZeroU32;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::path::Path;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use jiff::Timestamp;
use muster_core::ExitCode;
use muster_testkit::mem::{MemClock, MemStore};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixStream};
use tokio::time::{sleep, timeout};

use super::{Rig, mode, wait_until_it_answers};
use crate::admin::env::Env;
use crate::admin::error::AdminError;
use crate::admin::socket::{self, MAX_REQUEST, Probe, Reply, Request, SocketError};
use crate::admin::{Admin, AdminSocket, ArchiveEventsCommand, TokenCommand, serve_socket_in};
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
async fn the_socket_and_its_persistent_lock_are_mode_600() {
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
    let lock = path.with_added_extension("lock");
    let inode = fs::metadata(&lock).unwrap().ino();
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(&lock), 0o600);
    assert_eq!(mode(directory), 0o700);
    assert!(std::fs::metadata(&path).unwrap().file_type().is_socket());
    served.stop().await;
    // The socket is gone but the same lock inode remains available.
    assert!(!path.exists());
    assert_eq!(fs::metadata(&lock).unwrap().ino(), inode);
    File::open(&lock).unwrap().try_lock_shared().unwrap();
}

#[tokio::test]
async fn a_socket_nothing_listens_on_is_replaced() {
    let rig = Rig::new("127.0.0.1:1");
    rig.stale_socket();
    let path = rig.socket();
    assert!(fs::metadata(&path).unwrap().file_type().is_socket());
    let error = StdUnixStream::connect(&path).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::ConnectionRefused, "{error}");
    rig.hold_socket_lock().unlock().unwrap();
    assert_eq!(socket::probe(&path).unwrap(), Probe::Stopped);

    let _served = rig.serve(state(&rig), tokens()).await;
    assert_eq!(socket::probe(&path).unwrap(), Probe::Running);
    assert_eq!(mode(&path), 0o600);
    rig.run(EXPIRE).await.ok();
}

/// Direct maintenance commands still hold the lock when they reach the database. Dropping
/// a cancelled command releases it.
#[tokio::test]
async fn the_direct_commands_hold_the_lock_while_they_reach_the_database() {
    // Accepts connections and never answers, so each command waits at its first database call.
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rig = Rig::new(&silent.local_addr().unwrap().to_string());
    rig.password("admin.pass", "unused");
    let lock_path = rig.socket().with_added_extension("lock");
    let ids_file = rig.dir.path().join("ids.json");
    fs::write(&ids_file, r#"["ev1"]"#).unwrap();
    for command in [
        Admin::Migrate,
        Admin::ExpireAll { direct: true },
        Admin::ArchiveEvents(ArchiveEventsCommand::Select {
            out: rig.dir.path().join("selected.jsonl"),
            limit: NonZeroU32::new(1).unwrap(),
            from: None,
            direct: true,
        }),
        Admin::ArchiveEvents(ArchiveEventsCommand::Delete {
            ids_file,
            direct: true,
        }),
    ] {
        let label = format!("{command:?}");
        let mut running = Box::pin(rig.run(command));
        let (_connection, _) = tokio::select! {
            ran = &mut running => panic!("{label} ended: {:?}", ran.result),
            accepted = timeout(Duration::from_secs(10), silent.accept()) => {
                accepted.unwrap_or_else(|_| panic!("{label} never reached the database")).unwrap()
            }
        };
        assert_eq!(fs::read(&lock_path).unwrap_or_default(), b"A", "{label}");
        assert!(
            matches!(
                File::open(&lock_path).unwrap().try_lock_shared(),
                Err(TryLockError::WouldBlock)
            ),
            "{label}"
        );
        drop(running);
        File::open(&lock_path).unwrap().try_lock().unwrap();
        assert!(fs::read(&lock_path).unwrap().is_empty(), "{label}");
    }
}

#[tokio::test]
async fn a_live_socket_is_refused_even_when_the_lock_is_free() {
    let rig = Rig::new("127.0.0.1:1");
    let listener = rig.fake_socket();
    let path = rig.socket();
    let inode = fs::metadata(&path).unwrap().ino();
    let lock_path = path.with_added_extension("lock");
    assert!(!lock_path.exists());

    let error = socket::bind(&path).await.unwrap_err();
    assert!(matches!(error, SocketError::SocketInUse(ref socket) if *socket == path));
    assert_eq!(error.exit_code(), ExitCode::BadInput);
    assert!(error.to_string().contains("its lock was free"), "{error}");

    let ids_file = rig.dir.path().join("ids.json");
    fs::write(&ids_file, r#"["ev1"]"#).unwrap();
    for command in [
        Admin::Migrate,
        Admin::ExpireAll { direct: true },
        Admin::ArchiveEvents(ArchiveEventsCommand::Select {
            out: rig.dir.path().join("selected.jsonl"),
            limit: NonZeroU32::new(1).unwrap(),
            from: None,
            direct: true,
        }),
        Admin::ArchiveEvents(ArchiveEventsCommand::Delete {
            ids_file,
            direct: true,
        }),
    ] {
        let error = rig.run(command).await.err();
        assert!(
            matches!(&error, AdminError::Socket(SocketError::SocketInUse(socket)) if *socket == path),
            "{error}"
        );
        assert_eq!(error.exit_code(), ExitCode::BadInput);
    }

    assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
    assert!(StdUnixStream::connect(&path).is_ok());
    File::open(&lock_path).unwrap().try_lock_shared().unwrap();
    drop(listener);
    nothing_listens(&path).await;
    let _served = rig.serve(state(&rig), tokens()).await;
    rig.run(EXPIRE).await.ok();
}

/// Waits until nothing listens on the socket at `path`, whose listener was dropped. Another
/// test in this process may be starting a child then, which holds a copy of every descriptor
/// until it runs its program: the socket stays live for that moment.
async fn nothing_listens(path: &Path) {
    timeout(Duration::from_secs(60), async {
        while StdUnixStream::connect(path).is_ok() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the dropped listener is gone");
}

#[tokio::test]
async fn a_file_that_isnt_a_socket_is_left_alone() {
    let rig = Rig::new("127.0.0.1:1");
    let path = rig.socket();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "not a socket").unwrap();
    let probe_error = socket::probe(&path).unwrap_err();
    assert!(
        matches!(probe_error, SocketError::NotASocket(_)),
        "{probe_error}"
    );
    let error = socket::bind(&path).await.unwrap_err();
    assert!(matches!(error, SocketError::NotASocket(_)), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "not a socket");

    // A directory and a symlink are refused the same way before connecting.
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(matches!(
        socket::probe(&path),
        Err(SocketError::NotASocket(_))
    ));
    std::fs::remove_dir(&path).unwrap();
    std::os::unix::fs::symlink(rig.dir.path(), &path).unwrap();
    assert!(matches!(
        socket::probe(&path),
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
    let mut second = pin!(socket::bind(&path));
    assert!(
        second
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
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
    let second = timeout(Duration::from_secs(60), second)
        .await
        .unwrap()
        .unwrap();
    let second_state = state(&rig);
    let task = tokio::spawn(second.serve(second_state, tokens()));
    rig.run(EXPIRE).await.ok();
    task.abort();
}

#[tokio::test]
async fn a_stopping_server_leaves_a_socket_that_replaced_its_own() {
    let rig = Rig::new("127.0.0.1:1");
    let served = rig.serve(state(&rig), tokens()).await;
    std::fs::remove_file(rig.socket()).unwrap();
    let _other = rig.fake_socket();
    served.stop().await;
    assert!(rig.socket().exists());
    assert!(StdUnixStream::connect(rig.socket()).is_ok());
    assert_eq!(socket::probe(&rig.socket()).unwrap(), Probe::Stopped);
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
    // A connection that sends nothing, gets nothing; and the server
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
    // The server serves one client at a time, and this one never leaves: the command is
    // answered only because the server gives up on it, before the command does on the server.
    rig.run(EXPIRE).await.ok();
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
            rig.stale_socket();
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
async fn an_inaccessible_runtime_directory_prevents_direct_expiry() {
    let rig = Rig::new("127.0.0.1:1");
    let listener = rig.fake_socket();
    // The lock setup can repair modes on its own directory, but not on its parent.
    let runtime_dir = rig.env.runtime_dir.as_ref().unwrap();
    fs::set_permissions(runtime_dir, Permissions::from_mode(0o000)).unwrap();
    // Root passes every permission check, so there is nothing to see as root.
    let blocked = fs::metadata(rig.socket()).is_err();
    let ran = rig.run(Admin::ExpireAll { direct: true }).await;
    fs::set_permissions(runtime_dir, Permissions::from_mode(0o700)).unwrap();
    drop(listener);
    if blocked {
        // The command refuses before it reaches the database.
        let error = ran.result.unwrap_err();
        assert!(
            matches!(error, AdminError::Socket(SocketError::Setup { .. })),
            "{error}"
        );
        assert_eq!(error.exit_code(), ExitCode::BadInput);
    }
}

/// The commands that connect to SurrealDB themselves, so they must never run beside a server.
fn direct_commands(rig: &Rig) -> [Admin; 4] {
    [
        Admin::Migrate,
        Admin::ExpireAll { direct: true },
        Admin::ArchiveEvents(ArchiveEventsCommand::Select {
            out: rig.dir.path().join("archive.jsonl"),
            limit: NonZeroU32::MIN,
            from: None,
            direct: true,
        }),
        Admin::ArchiveEvents(ArchiveEventsCommand::Delete {
            ids_file: rig.dir.path().join("ids.json"),
            direct: true,
        }),
    ]
}

#[tokio::test]
async fn the_direct_commands_refuse_a_server_in_another_runtime_directory() {
    // As from cron or `sudo -u` without XDG_RUNTIME_DIR, while the server runs under
    // systemd with it: the server's socket is in a runtime directory the command doesn't use.
    let rig = Rig::new("127.0.0.1:1");
    let other = socket::socket_path(&rig.env.other_runtime_dirs[0]);
    fs::create_dir_all(other.parent().unwrap()).unwrap();

    let listener = StdUnixListener::bind(&other).unwrap();
    for command in direct_commands(&rig) {
        let error = rig.run(command).await.err();
        assert!(
            matches!(&error, AdminError::Socket(SocketError::SocketInUse(path)) if *path == other),
            "{error}"
        );
        assert_eq!(error.exit_code(), ExitCode::BadInput);
    }
    drop(listener);
    fs::remove_file(&other).unwrap();

    // A server that holds its lock but hasn't bound its socket yet.
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(other.with_added_extension("lock"))
        .unwrap();
    lock.lock().unwrap();
    // A child can still have the same open file description before close-on-exec.
    let inherited = lock.try_clone().unwrap();
    for command in direct_commands(&rig) {
        let error = rig.run(command).await.err();
        assert!(
            matches!(&error, AdminError::Socket(SocketError::LockHeld(path)) if *path == other),
            "{error}"
        );
    }
    lock.unlock().unwrap();
    drop(lock);

    // With neither, the commands get past the socket checks (and stop later, at a
    // password file the rig doesn't have).
    for command in direct_commands(&rig) {
        let error = rig.run(command).await.err();
        assert!(!matches!(error, AdminError::Socket(_)), "{error}");
    }
    drop(inherited);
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

#[test]
fn a_held_lock_says_to_leave_its_server_running_only_when_that_is_the_live_one() {
    // The one refusal names a scratch server's own socket, whose `musterd` is stopped before
    // a migration like any other, and the live socket beside it, which is left alone.
    let path = Path::new("/home/me/scratch/run/musterd/admin.sock");
    let message = SocketError::LockHeld(path.to_owned()).to_string();
    for part in [
        "stop `musterd` first, the one that answers on that socket,",
        "if that is the live `musterd` and yours is a scratch server, leave it running",
    ] {
        assert!(message.contains(part), "{message}");
    }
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
            matches!(&error, AdminError::Socket(SocketError::LockHeld(socket)) if *socket == path),
            "{error}"
        );
        assert_eq!(error.exit_code(), ExitCode::BadInput);
        let message = error.to_string();
        // It says which `musterd`, and where a scratch server's way is written.
        for part in [
            "stop `musterd` first",
            path.to_str().unwrap(),
            "docs/testing.md, \"A scratch server by hand\"",
        ] {
            assert!(message.contains(part), "{message}");
        }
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

    // Malformed requests are still refused with exit 1. Empty connections get no reply.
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
async fn a_held_lock_means_running_even_with_a_missing_or_stale_socket() {
    for (stale, expected) in [
        (false, ErrorKind::NotFound),
        (true, ErrorKind::ConnectionRefused),
    ] {
        let rig = Rig::new("127.0.0.1:1");
        let path = rig.socket();
        if stale {
            rig.stale_socket();
            assert!(fs::metadata(&path).unwrap().file_type().is_socket());
        } else {
            assert!(!path.exists());
        }

        let _lock = rig.hold_socket_lock();
        let other = File::open(path.with_added_extension("lock")).unwrap();
        assert!(matches!(
            other.try_lock_shared(),
            Err(TryLockError::WouldBlock)
        ));
        let error = StdUnixStream::connect(&path).unwrap_err();
        assert_eq!(error.kind(), expected, "{error}");

        assert_eq!(socket::probe(&path).unwrap(), Probe::Running);
        let error = socket::ask(&path, &Request::ExpireAll {})
            .await
            .unwrap_err();
        assert!(matches!(error, SocketError::Exchange { .. }), "{error}");
        assert_eq!(error.exit_code(), ExitCode::Unreachable);

        for command in [Admin::Migrate, Admin::ExpireAll { direct: true }] {
            let error = rig.run(command).await.err();
            assert!(
                matches!(&error, AdminError::Socket(SocketError::LockHeld(socket)) if *socket == path),
                "{error}"
            );
            assert_eq!(error.exit_code(), ExitCode::BadInput);
            assert!(
                error.to_string().contains("stop `musterd` first"),
                "{error}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_concurrent_claims_have_one_winner() {
    let rig = Rig::new("127.0.0.1:1");
    let path = rig.socket();
    assert!(!path.exists());
    let start = Arc::new(tokio::sync::Barrier::new(2));
    let claim_once = || {
        let path = path.clone();
        let start = Arc::clone(&start);
        tokio::spawn(async move {
            let mut binding = pin!(socket::bind(&path));
            start.wait().await;
            // Capture the first poll from both attempts, retaining any winning socket.
            poll_fn(|cx| Poll::Ready(binding.as_mut().poll(cx))).await
        })
    };
    let (first, second) = tokio::join!(claim_once(), claim_once());
    let winner = match (first.unwrap(), second.unwrap()) {
        (Poll::Ready(bound), Poll::Pending) | (Poll::Pending, Poll::Ready(bound)) => bound.unwrap(),
        results => panic!("expected one successful claim and one waiter, got {results:?}"),
    };
    assert_eq!(socket::probe(&path).unwrap(), Probe::Running);
    assert!(StdUnixStream::connect(&path).is_ok());
    drop(winner);
    assert_eq!(socket::probe(&path).unwrap(), Probe::Stopped);
    assert!(!path.exists());
}

#[tokio::test]
async fn a_listener_closing_mid_connect_makes_a_request_unreachable() {
    let rig = Rig::new("127.0.0.1:1");
    let path = rig.socket();
    let mut cx = Context::from_waker(Waker::noop());

    // On Linux, a connect queued on a listener that then closes fails with ECONNRESET.
    // macOS completes the connect instead, so the request fails during the exchange.
    #[cfg(target_os = "linux")]
    {
        let listener = rig.fake_socket();
        let mut connecting = pin!(UnixStream::connect(&path));
        assert!(connecting.as_mut().poll(&mut cx).is_pending());
        drop(listener);
        let error = connecting.await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ConnectionReset, "{error}");
        fs::remove_file(&path).unwrap();
    }

    let listener = rig.fake_socket();
    let mut asking = pin!(socket::ask(&path, &Request::ExpireAll {}));
    assert!(asking.as_mut().poll(&mut cx).is_pending());
    drop(listener);
    let error = asking.await.unwrap_err();
    assert_eq!(error.exit_code(), ExitCode::Unreachable, "{error}");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn a_full_backlog_cannot_hide_the_server_or_let_another_claim_its_socket() {
    let rig = Rig::new("127.0.0.1:1");
    let path = rig.socket();
    let lock = rig.hold_socket_lock();
    let listener =
        socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).unwrap();
    let addr = socket2::SockAddr::unix(&path).unwrap();
    listener.bind(&addr).unwrap();
    listener.listen(1).unwrap();
    let inode = fs::metadata(&path).unwrap().ino();

    // Fill the queue without accepting, then prove the kernel refuses another connect.
    let expected = if cfg!(target_os = "macos") {
        ErrorKind::ConnectionRefused
    } else {
        ErrorKind::WouldBlock
    };
    let mut held = Vec::new();
    loop {
        let client =
            socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).unwrap();
        client.set_nonblocking(true).unwrap();
        match client.connect(&addr) {
            Ok(()) => held.push(client),
            Err(error) => {
                assert_eq!(error.kind(), expected, "{error}");
                break;
            }
        }
        assert!(held.len() < 1024, "backlog never filled");
    }
    assert!(!held.is_empty());

    assert_eq!(socket::probe(&path).unwrap(), Probe::Running);
    let mut binding = pin!(socket::bind(&path));
    assert!(
        binding
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
    let error = socket::ask(&path, &Request::ExpireAll {})
        .await
        .unwrap_err();
    assert!(matches!(error, SocketError::Exchange { .. }), "{error}");
    assert_eq!(error.exit_code(), ExitCode::Unreachable, "{error}");

    // A manual lock removal or an old daemon can also leave a full queue with a free lock.
    lock.unlock().unwrap();
    let error = socket::bind(&path).await.unwrap_err();
    assert!(matches!(error, SocketError::SocketInUse(ref socket) if *socket == path));
    assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
}
