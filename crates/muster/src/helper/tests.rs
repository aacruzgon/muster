//! The helper served in this process, and helpers that go wrong in every way the CLI must not
//! notice. `tests/helper.rs` runs the real one.

use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::io::{BufReader, ErrorKind, Read as _};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::symlink;
use std::sync::mpsc;
use std::sync::{Arc, Barrier, Mutex};
use std::thread::{JoinHandle, sleep};
use std::time::Instant;

use muster_api::Method;
use muster_testkit::net::RefusingPort;
use serde_json::{Value, json};
use socket2::SockRef;

use self::keeping::{Keeping, Reply, Seen, ok};
use super::ipc::{Call, Failure, Hello, Waited, Welcome};
use super::process::{Options, serve};
use super::*;
use crate::client::{Client, ClientError, Policy};
use crate::config::{HelperMode, MachineToken, ServerUrl};

#[path = "../../tests/support/keeping.rs"]
mod keeping;

const TOKEN: &str = "machine-token-secret";

/// Long enough that no timer ends an attempt that is going to be answered.
fn patient() -> Policy {
    Policy {
        attempt: Duration::from_secs(20),
        connect: Duration::from_secs(20),
        deadline: Duration::from_secs(60),
        unreachable: Duration::from_secs(60),
        backoff: Duration::from_millis(10),
        ..Policy::default()
    }
}

fn options() -> Options {
    Options {
        idle: Duration::from_mins(10),
        connection_idle: Duration::from_mins(10),
        verbose: false,
    }
}

/// For a helper that is to refuse to serve: one that did all the same would soon end.
fn briefly() -> Options {
    Options {
        idle: Duration::from_millis(200),
        ..options()
    }
}

/// Waits for `what`, a minute at most.
#[track_caller]
fn until(what: &str, mut done: impl FnMut() -> bool) {
    let began = Instant::now();
    while !done() {
        assert!(began.elapsed() < Duration::from_mins(1), "never: {what}");
        sleep(Duration::from_millis(2));
    }
}

/// Waits for the helper to end, as it is to by itself.
#[track_caller]
fn ends(running: JoinHandle<Result<(), HelperError>>) {
    until("the helper ends", || running.is_finished());
    running.join().unwrap().unwrap();
}

/// A user's directories, short enough for a socket's path, and a program that is no helper.
struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    fn new(server: &str) -> Self {
        let home = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        fs::create_dir(home.dir.path().join("muster")).unwrap();
        home.point_at(server);
        fs::write(home.program(), "one").unwrap();
        home
    }

    fn point_at(&self, server: &str) {
        fs::write(
            self.dir.path().join("muster/config.toml"),
            format!("server = \"{server}\"\nmachine = \"mac\"\n"),
        )
        .unwrap();
    }

    fn program(&self) -> PathBuf {
        self.dir.path().join("program")
    }

    fn env(&self) -> Environment {
        Environment {
            xdg_config_home: Some(self.dir.path().to_owned()),
            xdg_state_home: Some(self.dir.path().join("state")),
            program: Some(self.program()),
            ..Environment::default()
        }
    }

    fn place(&self) -> Place {
        Place::of(&self.env()).unwrap()
    }

    /// Makes the helper's directory, as the helper does.
    fn make_directory(&self) -> Place {
        let place = self.place();
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&place.dir)
            .unwrap();
        place
    }

    /// Serves in this process until the helper is done.
    fn serve(&self, options: Options) -> JoinHandle<Result<(), HelperError>> {
        let env = self.env();
        let place = self.place();
        let served = std::thread::spawn(move || serve(&env, options));
        until("the helper listens", || {
            served.is_finished() || place.find() == Found::Socket
        });
        served
    }

    /// A client of `server` that goes through the helper here.
    fn client(&self, server: &str, policy: Policy) -> Client {
        let server: ServerUrl = server.parse().unwrap();
        let relay = Relay::to(&server, HelperMode::Always, &self.env()).unwrap();
        direct(server.as_str(), policy).with_helper(Some(relay))
    }

    /// A helper that does `script` with each connection, and the bytes each one got.
    fn false_helper(
        &self,
        script: impl Fn(&UnixStream, &mut Vec<u8>) + Send + 'static,
    ) -> Arc<Mutex<Vec<Vec<u8>>>> {
        let path = self.make_directory().socket();
        let listener = UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let heard = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&heard);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut got = Vec::new();
                script(&stream, &mut got);
                log.lock().unwrap().push(got);
            }
        });
        heard
    }
}

/// A client that has no helper.
fn direct(server: &str, policy: Policy) -> Client {
    Client::with_policy(
        server.parse().unwrap(),
        MachineToken::from_text_for_test(TOKEN),
        "mac:w1".parse().unwrap(),
        None,
        policy,
    )
}

fn read(client: &Client) -> Value {
    client.read("/ready", &[("limit", "2")]).unwrap()
}

fn note(client: &Client) -> Result<Value, ClientError> {
    client.write(Method::Post, "/tasks/uwb-1/notes", &json!({"text": "hi"}))
}

/// Reads a line into `got`.
fn hear_line(stream: &UnixStream, got: &mut Vec<u8>) -> Vec<u8> {
    let mut line = Vec::new();
    let mut byte = [0];
    while (&*stream).read(&mut byte).is_ok_and(|n| n == 1) {
        line.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
    }
    got.extend_from_slice(&line);
    line
}

fn say_welcome(mut stream: &UnixStream, version: u32, ready: bool, can: &[&str]) {
    let welcome = Welcome {
        muster_helper: version,
        ready,
        capabilities: can.iter().map(|&c| c.to_owned()).collect(),
    };
    let _ = ipc::send(&mut stream, None, &welcome, &[]);
}

/// Takes a whole call, as a real helper does before it connects to the server.
fn take_call(stream: &UnixStream, got: &mut Vec<u8>) -> Call {
    hear_line(stream, got);
    say_welcome(stream, ipc::VERSION, true, &[ipc::ATTEMPT]);
    let call: Call = serde_json::from_slice(&hear_line(stream, got)).unwrap();
    let mut body = vec![0; call.body.unwrap_or(0)];
    (&*stream).read_exact(&mut body).unwrap();
    got.extend(body);
    call
}

#[test]
fn commands_share_one_connection_and_send_what_they_would_send_directly() {
    let server = Keeping::start(|_, _| ok(r#"{"a":1}"#));
    let home = Home::new(&server.url());
    let _running = home.serve(options());
    let long = json!({"text": "long ".repeat(1000)});
    let all = |client: &dyn Fn() -> Client| {
        // Each a client of its own, as each command is.
        assert_eq!(read(&client()), json!({"a": 1}));
        let _ = note(&client()).unwrap();
        let _: Value = client()
            .write(Method::Patch, "/tasks/uwb-1", &long)
            .unwrap();
        let _: Value = client()
            .write_empty(Method::Post, "/tasks/uwb-1/unblock")
            .unwrap();
        let _: Value = client()
            .write_empty_with_query(Method::Delete, "/subscriptions", &[("project", "a b")])
            .unwrap();
    };
    all(&|| home.client(&server.url(), patient()));
    all(&|| direct(&server.url(), patient()));
    let seen = server.seen();
    let (through, directly) = seen.split_at(5);
    assert!(through.iter().all(|s| s.connection == 0), "{through:?}");
    let connections: Vec<usize> = directly.iter().map(|s| s.connection).collect();
    assert_eq!(connections, [1, 2, 3, 4, 5], "a connection each");
    // In one order, since ureq puts its own headers first and the relay passes one on.
    let same = |s: &Seen| {
        let mut lines: Vec<String> = s.head.lines().map(str::to_ascii_lowercase).collect();
        for line in &mut lines {
            // Random, and there in both.
            if line.starts_with("idempotency-key: ") {
                line.truncate(17);
            }
        }
        lines.sort();
        (lines, s.body.clone())
    };
    for (a, b) in through.iter().zip(directly) {
        assert_eq!(same(a), same(b));
    }
    assert_eq!(through[2].header("content-encoding"), Some("zstd"));
    assert_eq!(
        through[0].header("authorization"),
        Some("Bearer machine-token-secret")
    );
}

#[test]
fn a_servers_problem_and_its_versions_come_back_as_they_are() {
    let server = Keeping::start(|_, _| {
        let problem = muster_api::Problem::new(ExitCode::AlreadyClaimed, "held by pc:w9").unwrap();
        Reply::Answer(problem.status(), serde_json::to_string(&problem).unwrap())
    });
    let home = Home::new(&server.url());
    let _running = home.serve(options());
    let e = note(&home.client(&server.url(), patient())).unwrap_err();
    assert_eq!(e.exit_code(), ExitCode::AlreadyClaimed);
    assert!(matches!(&e, ClientError::Server(p) if p.detail() == "held by pc:w9"));
    assert_eq!(server.seen().len(), 1);
}

/// Every way a helper can fail before it begins to write: the command makes its request itself,
/// once, and a helper it doesn't know to be good never hears a credential.
#[test]
fn a_helper_that_fails_before_it_writes_costs_the_command_nothing() {
    type Script = fn(&UnixStream, &mut Vec<u8>);
    let before_the_call: [(&str, Script); 6] = [
        ("hangs up at once", |_, _| {}),
        ("hangs up on the greeting", |s, got| {
            hear_line(s, got);
        }),
        ("another version", |s, got| {
            hear_line(s, got);
            say_welcome(s, ipc::VERSION + 1, true, &[ipc::ATTEMPT]);
            hear_line(s, got);
        }),
        ("not ready", |s, got| {
            hear_line(s, got);
            say_welcome(s, ipc::VERSION, false, &[ipc::ATTEMPT]);
            hear_line(s, got);
        }),
        ("without the capability", |s, got| {
            hear_line(s, got);
            say_welcome(s, ipc::VERSION, true, &["other"]);
            hear_line(s, got);
        }),
        ("not a helper", |s, got| {
            hear_line(s, got);
            let _ = (&*s).write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
            hear_line(s, got);
        }),
    ];
    let after_the_call: [(&str, Script); 4] = [
        ("dies with the call", |s, got| {
            take_call(s, got);
        }),
        ("declines", |s, got| {
            take_call(s, got);
            let _ = (&*s).write_all(&[ipc::DECLINED]);
        }),
        ("says what it can't", |s, got| {
            take_call(s, got);
            let _ = (&*s).write_all(b"?");
        }),
        ("answers what it never sent", |s, got| {
            take_call(s, got);
            let answer = ipc::Answer {
                status: 200,
                headers: Vec::new(),
                body: 2,
            };
            let _ = ipc::send(&mut &*s, Some(ipc::ANSWER), &answer, b"{}");
        }),
    ];
    let cases = before_the_call
        .iter()
        .map(|c| (c, false))
        .chain(after_the_call.iter().map(|c| (c, true)));
    for ((name, script), told) in cases {
        let server = Keeping::start(|_, _| ok(r#"{"a":1}"#));
        let home = Home::new(&server.url());
        let heard = home.false_helper(*script);
        let client = home.client(&server.url(), patient());
        assert_eq!(note(&client).unwrap(), json!({"a": 1}), "{name}");
        assert_eq!(server.seen().len(), 1, "{name}");
        until(name, || heard.lock().unwrap().len() == 1);
        let got = String::from_utf8(heard.lock().unwrap()[0].clone()).unwrap();
        assert_eq!(got.contains(TOKEN), told, "{name}: {got}");
        // And the process's next request doesn't try it again.
        read(&client);
        assert_eq!(heard.lock().unwrap().len(), 1, "{name}");
    }
}

/// A helper that takes the connection and says nothing is waited for a moment, not for the
/// attempt's time, which is minutes here.
#[test]
fn a_silent_helper_is_not_waited_for() {
    let server = Keeping::start(|_, _| ok(r#"{"a":1}"#));
    let home = Home::new(&server.url());
    let (done, finished) = mpsc::channel::<()>();
    home.false_helper(move |_, _| {
        let _ = finished.recv();
    });
    let slow = Policy {
        attempt: Duration::from_mins(5),
        deadline: Duration::from_mins(10),
        ..patient()
    };
    let began = Instant::now();
    read(&home.client(&server.url(), slow));
    assert!(began.elapsed() < Duration::from_mins(1));
    drop(done);
}

/// A helper that dies once it has begun to write leaves the same doubt as a lost connection: the
/// CLI sends the write again under the same key.
#[test]
fn a_write_the_helper_began_is_sent_again_under_its_key() {
    let server = Keeping::start(|_, _| ok(r#"{"a":1}"#));
    let home = Home::new(&server.url());
    let (keys, key) = mpsc::channel();
    home.false_helper(move |s, got| {
        let call = take_call(s, got);
        let _ = (&*s).write_all(&[ipc::WRITING]);
        let sent = call.headers.iter().find(|(k, _)| k == "idempotency-key");
        keys.send(sent.unwrap().1.clone()).unwrap();
    });
    assert_eq!(
        note(&home.client(&server.url(), patient())).unwrap(),
        json!({"a": 1})
    );
    let seen = server.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0].header("idempotency-key"),
        Some(key.recv().unwrap().as_str())
    );
}

/// The error of a write that was sent and never answered, the server then gone: the same with
/// the helper as without, deadline included, since it says the server may have applied it.
#[test]
fn a_write_whose_answer_is_lost_is_reported_as_without_the_helper() {
    let policy = Policy {
        unreachable: Duration::from_millis(150),
        deadline: Duration::from_millis(900),
        ..Policy::default()
    };
    let lost = |through: bool| {
        let gone = Arc::new(Mutex::new(None::<Keeping>));
        let (hung, was_hung) = mpsc::channel();
        let server = Keeping::start(move |_, _| {
            hung.send(()).unwrap();
            Reply::HangUp
        });
        let url = server.url();
        *gone.lock().unwrap() = Some(server);
        // Once it has taken the first attempt, the server goes away.
        let stopping = Arc::clone(&gone);
        let stopper = std::thread::spawn(move || {
            was_hung.recv().unwrap();
            *stopping.lock().unwrap() = None;
        });
        let home = Home::new(&url);
        let _served = through.then(|| home.serve(options()));
        let client = if through {
            home.client(&url, policy)
        } else {
            direct(&url, policy)
        };
        let e = note(&client).unwrap_err();
        stopper.join().unwrap();
        let ClientError::Unreachable {
            deadline, source, ..
        } = &e
        else {
            panic!("{e:?}");
        };
        (e.exit_code(), *deadline, source.to_string())
    };
    let through = lost(true);
    assert_eq!(through.0, ExitCode::Unreachable);
    assert_eq!(through.1, policy.deadline, "the attempt reached the server");
    assert_eq!(through, lost(false));
}

/// N7 and its one exception. A server that can't be connected to is given up on after 3 s, and
/// only a request the helper wrote to a kept connection that had died unnoticed gets the whole
/// 5 s: it may have arrived.
#[test]
fn only_a_dead_kept_connection_outlasts_the_limit_for_an_unreachable_server() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Kept {
        /// Open, but nobody reads it, as when the network dropped it.
        Dead,
        /// Closed by the server, as when `musterd` stops.
        Closed,
        /// None: the command has no helper.
        None,
    }

    let default = Policy::default();
    assert_eq!(default.unreachable, Duration::from_secs(3));
    assert_eq!(default.deadline, Duration::from_secs(5));
    // The same two limits, shorter.
    let policy = Policy {
        attempt: Duration::from_millis(500),
        connect: Duration::from_millis(200),
        unreachable: Duration::from_millis(600),
        deadline: Duration::from_millis(1500),
        ..default
    };
    for (kept, limit) in [
        (Kept::Dead, policy.deadline),
        (Kept::Closed, policy.unreachable),
        (Kept::None, policy.unreachable),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let url = format!("http://{address}");
        // A second connection, open to the end of the case, holds the port once the listener
        // is gone: it refuses connections, and no other test's server can be given it and
        // answer in this one's place.
        let held = (
            TcpStream::connect(address).unwrap(),
            listener.accept().unwrap().0,
        );
        // Not even one that names it, as std's `SO_REUSEADDR` would otherwise let it.
        SockRef::from(&held.1).set_reuse_address(false).unwrap();
        // Answers one request, and takes no other connection.
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            drop(listener);
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let answer = b"HTTP/1.1 200 OK\r\nMuster-API-Version: 1\r\nMuster-Min-CLI-Version: 0.1.0\r\nContent-Length: 2\r\n\r\n{}";
            stream.write_all(answer).unwrap();
            stream
        });
        let home = Home::new(&url);
        let _served = (kept != Kept::None).then(|| home.serve(options()));
        let client = |policy| match kept {
            Kept::None => direct(&url, policy),
            _ => home.client(&url, policy),
        };
        read(&client(patient()));
        let stream = server.join().unwrap();
        let _open = (kept == Kept::Dead).then_some(stream);
        let refused = TcpStream::connect(address).map_err(|e| e.kind());
        assert_eq!(
            refused.unwrap_err(),
            ErrorKind::ConnectionRefused,
            "{kept:?}"
        );
        // FORCING: a listener that names the port is turned away.
        let came = TcpListener::bind(address).map_err(|e| e.kind());
        assert_eq!(came.map(drop), Err(ErrorKind::AddrInUse), "{kept:?}");
        let began = Instant::now();
        let e = note(&client(policy)).unwrap_err();
        let took = began.elapsed();
        assert_eq!(e.exit_code(), ExitCode::Unreachable, "{kept:?}");
        let ClientError::Unreachable { deadline, .. } = &e else {
            panic!("{kept:?}: {e:?}");
        };
        assert_eq!(*deadline, limit, "{kept:?}");
        // It used that time, less the last pause.
        assert!(took + policy.backoff * 3 / 2 >= limit, "{kept:?}: {took:?}");
    }
}

#[test]
fn failures_of_the_answer_itself_read_the_same_through_the_helper() {
    // Over ureq's 10 MiB.
    let big = format!("\"{}\"", "x".repeat(11 * 1024 * 1024));
    let server = Keeping::start(move |_, _| ok(&big));
    let home = Home::new(&server.url());
    let _running = home.serve(options());
    let error = |client: Client| {
        let e = client.read::<Value>("/ready", &[]).unwrap_err();
        crate::error::CliError::from(e).problem()
    };
    let through = error(home.client(&server.url(), patient()));
    assert_eq!(server.seen().len(), 1, "not a failure to retry");
    assert_eq!(through, error(direct(&server.url(), patient())));

    for failure in [
        ureq::Error::Timeout(ureq::Timeout::Resolve),
        ureq::Error::Timeout(ureq::Timeout::Connect),
        ureq::Error::Timeout(ureq::Timeout::Global),
        ureq::Error::Io(io::Error::from_raw_os_error(nix::libc::ECONNRESET)),
        ureq::Error::Io(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "Peer disconnected",
        )),
        ureq::Error::BodyExceedsLimit(7),
        ureq::Error::LargeResponseHeader(9, 8),
    ] {
        let line = serde_json::to_string(&Failure::from(&failure)).unwrap();
        let back: Failure = serde_json::from_str(&line).unwrap();
        assert_eq!(ureq::Error::from(back).to_string(), failure.to_string());
    }
    assert_eq!(
        Failure::from(&ureq::Error::Timeout(ureq::Timeout::Global)),
        Failure::Timeout(Waited::Whole)
    );
}

/// The attempt's own time runs out in the helper, and the retry finds the answer.
#[test]
fn a_server_that_doesnt_answer_in_time_is_asked_again_under_the_same_key() {
    let server = Keeping::start(|n, _| {
        if n == 0 {
            sleep(Duration::from_secs(3));
        }
        ok(r#"{"a":1}"#)
    });
    let home = Home::new(&server.url());
    let _running = home.serve(options());
    let policy = Policy {
        attempt: Duration::from_millis(400),
        ..patient()
    };
    assert_eq!(
        note(&home.client(&server.url(), policy)).unwrap(),
        json!({"a": 1})
    );
    let seen = server.seen();
    assert!(seen.len() >= 2, "{seen:?}");
    assert_eq!(
        seen[0].header("idempotency-key"),
        seen[1].header("idempotency-key")
    );
}

fn busy() -> Reply {
    let problem = muster_api::Problem::new(ExitCode::Busy, "busy").unwrap();
    Reply::Answer(problem.status(), serde_json::to_string(&problem).unwrap())
}

/// A busy answer refuses only the attempt it answers: after one whose answer was lost in the
/// helper, the command says so, as it does without one.
#[test]
fn a_busy_write_after_an_answer_the_helper_lost_says_it_may_have_committed() {
    for lost in [false, true] {
        let server = Keeping::start(move |n, _| {
            if lost && n == 0 {
                sleep(Duration::from_secs(3));
            }
            busy()
        });
        let home = Home::new(&server.url());
        let _running = home.serve(options());
        let policy = if lost {
            Policy {
                attempt: Duration::from_millis(400),
                ..patient()
            }
        } else {
            patient()
        };
        let e = note(&home.client(&server.url(), policy)).unwrap_err();
        let ClientError::Server(problem) = e else {
            panic!("{e:?}");
        };
        assert_eq!(problem.code(), ExitCode::Busy);
        let detail = problem.detail();
        assert_eq!(detail.contains("may have committed"), lost, "{detail}");
    }
}

/// Once the helper has the whole call, the CLI can't rule out a write even if the helper
/// never says it began one. Keep the socket open until the retry has been answered.
#[test]
fn a_busy_write_after_the_helper_stalls_says_it_may_have_committed() {
    let server = Keeping::start(|_, _| busy());
    let home = Home::new(&server.url());
    let (keys, key) = mpsc::channel();
    let (done, finished) = mpsc::channel::<()>();
    home.false_helper(move |s, got| {
        let call = take_call(s, got);
        let sent = call.headers.iter().find(|(k, _)| k == "idempotency-key");
        keys.send(sent.unwrap().1.clone()).unwrap();
        // End a hang if the client loses its own timeout.
        let _ = finished.recv_timeout(Duration::from_mins(1));
    });
    let policy = Policy {
        attempt: Duration::from_millis(400),
        ..patient()
    };
    let e = note(&home.client(&server.url(), policy)).unwrap_err();
    drop(done);
    let key = key.try_recv().unwrap();
    // A slow answer can take more than one attempt. Every retry must keep the key.
    let seen = server.seen();
    assert!(!seen.is_empty());
    for request in &seen {
        assert_eq!(request.header("idempotency-key"), Some(key.as_str()));
    }
    let ClientError::Server(problem) = e else {
        panic!("{e:?}");
    };
    assert_eq!(problem.code(), ExitCode::Busy);
    let detail = problem.detail();
    assert!(detail.contains("may have committed"), "{detail}");
}

/// What isn't as the helper makes it is never connected to, and the helper refuses it too.
#[test]
fn a_directory_or_socket_others_could_have_made_is_left_alone() {
    type Spoil<'a> = &'a dyn Fn(&Place);

    let private = |home: &Home| {
        let place = home.make_directory();
        let listener = UnixListener::bind(place.socket()).unwrap();
        fs::set_permissions(place.socket(), fs::Permissions::from_mode(0o600)).unwrap();
        (place, listener)
    };
    let mode = |path: PathBuf, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    let moved = |path: PathBuf| {
        let real = path.with_extension("real");
        fs::rename(&path, &real).unwrap();
        symlink(real, path).unwrap();
    };
    let spoil: [(&str, Spoil<'_>); 6] = [
        ("open directory", &|p| mode(p.dir.clone(), 0o755)),
        ("group's directory", &|p| mode(p.dir.clone(), 0o770)),
        ("linked directory", &|p| moved(p.dir.clone())),
        ("open socket", &|p| mode(p.socket(), 0o666)),
        ("linked socket", &|p| moved(p.socket())),
        ("not a socket", &|p| {
            fs::remove_file(p.socket()).unwrap();
            fs::write(p.socket(), "").unwrap();
            mode(p.socket(), 0o600);
        }),
    ];
    for (name, spoil) in spoil {
        let server = Keeping::start(|_, _| ok(r#"{"a":1}"#));
        let home = Home::new(&server.url());
        let (place, listener) = private(&home);
        assert_eq!(place.find(), Found::Socket, "{name}: the case starts good");
        spoil(&place);
        assert_eq!(place.find(), Found::Unsafe, "{name}");
        assert_eq!(
            read(&home.client(&server.url(), patient())),
            json!({"a": 1}),
            "{name}"
        );
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock,
            "{name}: connected to"
        );
        let refused = serve(&home.env(), briefly()).unwrap_err();
        assert!(
            matches!(
                refused,
                HelperError::Directory(_) | HelperError::NotASocket(_) | HelperError::InUse(_)
            ),
            "{name}: {refused:?}"
        );
        assert!(
            fs::symlink_metadata(place.socket()).is_ok(),
            "{name}: removed"
        );
    }
}

#[test]
fn a_lock_that_isnt_a_private_file_is_refused() {
    let home = Home::new("http://192.0.2.1:1");
    let place = home.make_directory();
    let target = home.dir.path().join("precious");
    fs::write(&target, "kept").unwrap();
    symlink(&target, place.lock()).unwrap();
    let e = serve(&home.env(), briefly()).unwrap_err();
    assert!(matches!(e, HelperError::Setup { .. }), "{e:?}");
    assert_eq!(fs::read_to_string(&target).unwrap(), "kept");
    fs::remove_file(place.lock()).unwrap();
    fs::write(place.lock(), "").unwrap();
    fs::set_permissions(place.lock(), fs::Permissions::from_mode(0o644)).unwrap();
    let e = serve(&home.env(), briefly()).unwrap_err();
    assert!(matches!(e, HelperError::Lock(_)), "{e:?}");
}

/// A command may start a helper and its home be gone before the helper looks.
#[test]
fn a_helper_without_a_configuration_makes_nothing() {
    let home = Home::new("http://192.0.2.1:1");
    fs::remove_file(home.dir.path().join("muster/config.toml")).unwrap();
    let e = serve(&home.env(), briefly()).unwrap_err();
    assert!(matches!(e, HelperError::Config(_)), "{e:?}");
    assert!(!home.dir.path().join("state").exists());
}

#[test]
fn a_file_of_another_users_isnt_private_whatever_its_mode() {
    let (ours, _theirs) = UnixStream::pair().unwrap();
    assert!(is_same_user(&ours));

    let home = Home::new("http://192.0.2.1:1");
    let mine = fs::metadata(home.program()).unwrap();
    assert!(is_private(&mine, mine.mode() & 0o777));
    // Root's, or whoever they show as in a user namespace.
    let me = nix::unistd::geteuid().as_raw();
    let Some(theirs) = ["/", "/etc/passwd", "/dev/null", "/usr/bin/env"]
        .into_iter()
        .filter_map(|path| fs::metadata(path).ok())
        .find(|found| found.uid() != me)
    else {
        eprintln!("not checked: every file looked at is this user's, {me}");
        return;
    };
    assert!(!is_private(&theirs, theirs.mode() & 0o777));
}

#[test]
fn a_dead_helpers_socket_is_passed_over_and_then_replaced() {
    let server = Keeping::start(|_, _| ok(r#"{"a":1}"#));
    let home = Home::new(&server.url());
    let place = home.make_directory();
    // Its listener is gone, and its file is left.
    drop(UnixListener::bind(place.socket()).unwrap());
    fs::set_permissions(place.socket(), fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(place.find(), Found::Socket);
    read(&home.client(&server.url(), patient()));
    // `Home::serve` would take the old socket for the new helper's.
    let env = home.env();
    let _served = std::thread::spawn(move || serve(&env, options()));
    until("the new helper listens", || {
        UnixStream::connect(place.socket()).is_ok()
    });
    read(&home.client(&server.url(), patient()));
    read(&home.client(&server.url(), patient()));
    let connections: Vec<usize> = server.seen().iter().map(|s| s.connection).collect();
    assert_eq!(connections, [0, 1, 1]);
}

#[test]
fn one_of_many_helpers_started_at_once_stays() {
    let home = Home::new("http://192.0.2.1:1");
    let gate = Arc::new(Barrier::new(8));
    let served: Vec<_> = (0..8)
        .map(|_| {
            let (env, gate) = (home.env(), Arc::clone(&gate));
            let options = Options {
                // Longer than the others take to find the lock held.
                idle: Duration::from_secs(3),
                ..options()
            };
            std::thread::spawn(move || {
                gate.wait();
                serve(&env, options)
            })
        })
        .collect();
    let ended: Vec<_> = served.into_iter().map(|s| s.join().unwrap()).collect();
    let stayed = ended.iter().filter(|e| e.is_ok()).count();
    let refused = ended
        .iter()
        .filter(|e| matches!(e, Err(HelperError::Running(_))))
        .count();
    assert_eq!((stayed, refused), (1, 7), "{ended:?}");
}

/// Eight commands' requests are all at the server at once, each on a connection of its own, and
/// each gets its own answer.
#[test]
fn commands_at_once_go_through_one_helper() {
    let gate = Barrier::new(8);
    let server = Keeping::start(move |_, seen| {
        // Nobody is answered until all eight have arrived.
        gate.wait();
        ok(&format!("{:?}", seen.line()))
    });
    let home = Home::new(&server.url());
    let _running = home.serve(options());
    let accepted = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for i in 0..8 {
            let client = home.client(&server.url(), patient());
            let accepted = &accepted;
            scope.spawn(move || {
                let got: String = client.read(&format!("/tasks/uwb-{i}"), &[]).unwrap();
                assert_eq!(got, format!("GET /v1/tasks/uwb-{i}"));
                accepted.fetch_add(1, Ordering::SeqCst);
            });
        }
    });
    assert_eq!(accepted.into_inner(), 8);
    assert_eq!(server.seen().len(), 8);
    // The next eight, one by one, open no more.
    let most = server.seen().iter().map(|s| s.connection).max().unwrap();
    assert_eq!(most, 7);
}

#[test]
fn a_command_past_the_most_at_once_is_turned_away_to_its_own_connection() {
    let server = Keeping::start(|_, _| ok(r#"{"a":1}"#));
    let home = Home::new(&server.url());
    let _running = home.serve(options());
    let socket = home.place().socket();
    // Each takes a place, and says nothing yet.
    let mut waiting: Vec<_> = (0..MAX_CALLS)
        .map(|_| UnixStream::connect(&socket).unwrap())
        .collect();
    let mut turned_away = UnixStream::connect(&socket).unwrap();
    assert_eq!(turned_away.read(&mut [0]).unwrap_or(0), 0, "hung up on");
    read(&home.client(&server.url(), patient()));
    assert_eq!(server.seen().len(), 1);
    // One of those with a place is served.
    let first = &mut waiting[0];
    let hello = Hello {
        muster_helper: ipc::VERSION,
    };
    ipc::send(first, None, &hello, &[]).unwrap();
    let welcome: Welcome = ipc::receive(&mut BufReader::new(&*first)).unwrap();
    assert!(welcome.takes_an_attempt());
}

#[test]
fn the_helper_ends_when_nobody_has_used_it_and_not_while_somebody_does() {
    let place = Arc::new(Mutex::new(None::<Place>));
    let during = Arc::clone(&place);
    let server = Keeping::start(move |_, _| {
        // Three times as long as an idle helper stays, and it is there for others still.
        sleep(Duration::from_millis(1500));
        let found = during.lock().unwrap().as_ref().unwrap().find();
        ok(&format!("\"{found:?}\""))
    });
    let home = Home::new(&server.url());
    *place.lock().unwrap() = Some(home.place());
    let running = home.serve(Options {
        idle: Duration::from_millis(500),
        ..options()
    });
    assert_eq!(
        read(&home.client(&server.url(), patient())),
        json!("Socket")
    );
    assert_eq!(server.seen()[0].connection, 0);
    assert_eq!(server.seen().len(), 1, "the helper stayed to the end");
    ends(running);
    assert_eq!(home.place().find(), Found::Nothing);
    // The lock's file stays, free.
    assert!(home.place().lock().exists());
    drop(home.place().take_lock().unwrap());
}

/// A greeting from another version, over and over, doesn't keep an old helper alive.
#[test]
fn a_command_of_another_version_isnt_served_and_isnt_use() {
    let home = Home::new("http://192.0.2.1:1");
    let running = home.serve(Options {
        idle: Duration::from_millis(500),
        ..options()
    });
    let socket = home.place().socket();
    let mut greeted = 0;
    until("the helper ends", || {
        if let Ok(mut stream) = UnixStream::connect(&socket) {
            let hello = Hello {
                muster_helper: ipc::VERSION + 1,
            };
            if ipc::send(&mut stream, None, &hello, &[]).is_ok()
                && let Ok(welcome) = ipc::receive::<Welcome>(&mut BufReader::new(&stream))
            {
                assert!(!welcome.ready);
                assert_eq!(welcome.muster_helper, ipc::VERSION);
                greeted += 1;
            }
        }
        running.is_finished()
    });
    assert!(greeted > 0);
    ends(running);
}

#[test]
fn a_restarted_server_is_connected_to_again() {
    let mut first = Keeping::start(|_, _| ok(r#"{"a":1}"#));
    let home = Home::new(&first.url());
    let _running = home.serve(options());
    read(&home.client(&first.url(), patient()));
    read(&home.client(&first.url(), patient()));
    assert!(first.seen().iter().all(|s| s.connection == 0));
    first.stop();
    // FORCING: the connections that were open still hold the port, so no port 0 is given it
    // before `Keeping::on` takes it again.
    let other = tokio::net::TcpSocket::new_v4().unwrap();
    let came = other.bind(first.address).map_err(|e| e.kind());
    assert_eq!(came, Err(ErrorKind::AddrInUse));
    let second = Keeping::on(first.address, |_, _| ok(r#"{"a":2}"#));
    for _ in 0..2 {
        assert_eq!(
            read(&home.client(&second.url(), patient())),
            json!({"a": 2})
        );
    }
    // The helper found the old connection closed, and both came on its next one: a command that
    // had to turn to its own would have made another.
    let connections: Vec<usize> = second.seen().iter().map(|s| s.connection).collect();
    assert_eq!(connections, [0, 0]);
}

/// The server closes the kept connection as the request arrives on it, which a pool can't see
/// beforehand.
#[test]
fn a_kept_connection_that_ends_under_a_write_is_a_lost_answer() {
    let server = Keeping::start(|n, _| match n {
        1 => Reply::HangUp,
        _ => ok(r#"{"a":1}"#),
    });
    let home = Home::new(&server.url());
    let _running = home.serve(options());
    read(&home.client(&server.url(), patient()));
    note(&home.client(&server.url(), patient())).unwrap();
    let seen = server.seen();
    let connections: Vec<usize> = seen.iter().map(|s| s.connection).collect();
    assert_eq!(connections, [0, 0, 1]);
    assert_eq!(
        seen[1].header("idempotency-key"),
        seen[2].header("idempotency-key")
    );
}

#[test]
fn the_helper_forwards_only_to_the_configured_server_and_only_under_v1() {
    let server = Keeping::start(|_, _| ok(r#"{"a":1}"#));
    let other = Keeping::start(|_, _| ok(r#"{"a":2}"#));
    let home = Home::new(&server.url());
    let _running = home.serve(options());
    let ask = |origin: String, path: &str| {
        let stream = UnixStream::connect(home.place().socket()).unwrap();
        let hello = Hello {
            muster_helper: ipc::VERSION,
        };
        ipc::send(&mut &stream, None, &hello, &[]).unwrap();
        let mut input = BufReader::new(&stream);
        assert!(ipc::receive::<Welcome>(&mut input).unwrap().ready);
        let call = Call {
            origin,
            path: path.to_owned(),
            method: "GET".to_owned(),
            headers: Vec::new(),
            body: None,
            whole: Duration::from_secs(20),
            connect: Duration::from_secs(20),
        };
        ipc::send(&mut &stream, None, &call, &[]).unwrap();
        let mut tag = [0];
        input.read_exact(&mut tag).unwrap();
        tag[0]
    };
    assert_eq!(ask(other.url(), "/v1/ready"), ipc::DECLINED);
    assert_eq!(ask(server.url(), "/metrics"), ipc::DECLINED);
    assert_eq!(ask(server.url(), "@evil.example/v1/"), ipc::DECLINED);
    assert!(server.seen().is_empty() && other.seen().is_empty());
    assert_eq!(ask(server.url(), "/v1/ready"), ipc::WRITING);
    // A command configured for another server goes there itself; once the file changes, through
    // the helper.
    assert_eq!(read(&home.client(&other.url(), patient())), json!({"a": 2}));
    home.point_at(&other.url());
    for _ in 0..2 {
        read(&home.client(&other.url(), patient()));
    }
    let connections: Vec<usize> = other.seen().iter().map(|s| s.connection).collect();
    assert_eq!(connections, [0, 1, 1]);
}

#[test]
fn a_replaced_program_ends_the_helper() {
    let server = Keeping::start(|_, _| ok(r#"{"a":1}"#));
    let home = Home::new(&server.url());
    let running = home.serve(options());
    read(&home.client(&server.url(), patient()));
    // As a deploy replaces it: another file moved into its place.
    let new = home.dir.path().join("new");
    fs::write(&new, "two").unwrap();
    fs::rename(&new, home.program()).unwrap();
    read(&home.client(&server.url(), patient()));
    ends(running);
    let connections: Vec<usize> = server.seen().iter().map(|s| s.connection).collect();
    assert_eq!(connections, [0, 1], "the second command used its own");
}

#[test]
fn a_helper_that_cant_connect_leaves_it_to_the_command_and_ends() {
    // Held, so that no other test's server answers there.
    let port = RefusingPort::hold();
    let home = Home::new(&port.url());
    // FORCING: a listener that names the port is turned away.
    let came = TcpListener::bind(port.addr()).map_err(|e| e.kind());
    assert_eq!(came.map(drop), Err(ErrorKind::AddrInUse));
    let running = home.serve(options());
    let policy = Policy {
        deadline: Duration::from_millis(400),
        unreachable: Duration::from_millis(400),
        ..Policy::default()
    };
    let error = |client: Client| {
        let e = client.read::<Value>("/ready", &[]).unwrap_err();
        crate::error::CliError::from(e).problem()
    };
    let through = error(home.client(&port.url(), policy));
    assert_eq!(through, error(direct(&port.url(), policy)));
    ends(running);
}

#[test]
fn a_relay_is_for_a_remote_server_unless_it_is_asked_for() {
    use HelperMode::{Always, Auto, Off};

    let home = Home::new("http://192.0.2.1:7070");
    let relay = |server: &str, mode, env: &Environment| {
        Relay::to(&server.parse().unwrap(), mode, env).is_some()
    };
    let env = home.env();
    assert!(relay("http://192.0.2.1:7070", Auto, &env));
    assert!(relay("https://muster.example", Auto, &env));
    assert!(!relay("http://127.0.0.1:7070", Auto, &env));
    assert!(relay("http://127.0.0.1:7070", Always, &env));
    for mode in [Auto, Always] {
        assert!(!relay("/run/musterd/api.sock", mode, &env));
    }
    for server in ["http://192.0.2.1:7070", "http://127.0.0.1:7070"] {
        assert!(!relay(server, Off, &env));
    }
    // A certificate checked against roots of this process's own is checked by this process.
    let own_roots = Environment {
        own_roots: true,
        ..home.env()
    };
    assert!(!relay("https://muster.example", Auto, &own_roots));
    assert!(relay("http://192.0.2.1:7070", Auto, &own_roots));
    // With no program or place there is none to start or find.
    let program = None;
    assert!(!relay(
        "http://192.0.2.1:7070",
        Auto,
        &Environment {
            program,
            ..home.env()
        }
    ));
    let nowhere = Environment {
        xdg_state_home: None,
        ..home.env()
    };
    assert!(!relay("http://192.0.2.1:7070", Auto, &nowhere));
}

/// Writes a lock as a helper that started `ago` left it, but with this mode.
fn write_lock(place: &Place, mode: u32, ago: Duration) {
    // One from before may not be writable.
    let _ = fs::remove_file(place.lock());
    fs::write(place.lock(), "1\n").unwrap();
    fs::set_permissions(place.lock(), fs::Permissions::from_mode(mode)).unwrap();
    File::options()
        .write(true)
        .open(place.lock())
        .unwrap()
        .set_modified(SystemTime::now() - ago)
        .unwrap();
}

/// A helper that can't take its lock fails at once, so no command starts one.
#[test]
fn no_helper_is_started_while_its_lock_is_one_it_would_refuse() {
    let old = START_PAUSE * 2;
    let home = Home::new("http://192.0.2.1:1");
    assert!(home.place().may_start(), "no directory yet");
    let place = home.make_directory();
    assert!(place.may_start(), "no lock yet");
    write_lock(&place, 0o600, old);
    assert!(place.may_start());
    write_lock(&place, 0o600, Duration::ZERO);
    assert!(!place.may_start(), "another has just started");
    for mode in [0o644, 0o660, 0o400] {
        write_lock(&place, 0o600, old);
        fs::set_permissions(place.lock(), fs::Permissions::from_mode(mode)).unwrap();
        assert!(!place.may_start(), "{mode:o}");
    }
    write_lock(&place, 0o600, old);
    let real = place.dir.join("real");
    fs::rename(place.lock(), &real).unwrap();
    symlink(&real, place.lock()).unwrap();
    assert!(!place.may_start(), "a symbolic link");
    fs::remove_file(place.lock()).unwrap();
    fs::create_dir(place.lock()).unwrap();
    assert!(!place.may_start(), "a directory");
}

/// What a helper is started with: its one argument, and no variable but the directories.
#[test]
fn a_helper_is_started_once_and_with_nothing_secret() {
    let server = Keeping::start(|_, _| ok(r#"{"a":1}"#));
    let home = Home::new(&server.url());
    let out = home.dir.path().join("out");
    muster_testkit::script::write_executable(
        &home.program(),
        &format!(
            "#!/bin/sh\n{{ echo \"$@\"; /usr/bin/env; }} >> '{0}.part'\nmv '{0}.part' '{0}'\n",
            out.display()
        ),
    );
    let client = home.client(&server.url(), patient());
    read(&client);
    until("it started", || out.exists());
    let said = fs::read_to_string(&out).unwrap();
    let mut lines = said.lines();
    assert_eq!(lines.next(), Some("helper"));
    for line in lines {
        let name = line.split('=').next().unwrap();
        assert!(
            // The shell sets the last three itself.
            ["XDG_CONFIG_HOME", "XDG_STATE_HOME", "PWD", "SHLVL", "_"].contains(&name),
            "{line}"
        );
    }
    assert!(!said.contains(TOKEN));
    // The same process doesn't start another, nor does one that finds a lock just written.
    fs::remove_file(&out).unwrap();
    read(&client);
    let place = home.make_directory();
    write_lock(&place, 0o600, Duration::ZERO);
    read(&home.client(&server.url(), patient()));
    // Nor does one that finds a lock no helper would take, however old.
    write_lock(&place, 0o644, START_PAUSE * 2);
    read(&home.client(&server.url(), patient()));
    // With an old lock that is right, one does, which shows the three before had time to.
    write_lock(&place, 0o600, START_PAUSE * 2);
    read(&home.client(&server.url(), patient()));
    until("another started", || out.exists());
    assert_eq!(
        fs::read_to_string(&out)
            .unwrap()
            .matches("helper\n")
            .count(),
        1
    );
}

// FORCING: the two tests as they were, with the port taken.
#[test]
fn forced_old_only_a_dead_kept_connection() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Kept {
        /// Open, but nobody reads it, as when the network dropped it.
        Dead,
        /// Closed by the server, as when `musterd` stops.
        Closed,
        /// None: the command has no helper.
        None,
    }

    let default = Policy::default();
    assert_eq!(default.unreachable, Duration::from_secs(3));
    assert_eq!(default.deadline, Duration::from_secs(5));
    // The same two limits, shorter.
    let policy = Policy {
        attempt: Duration::from_millis(500),
        connect: Duration::from_millis(200),
        unreachable: Duration::from_millis(600),
        deadline: Duration::from_millis(1500),
        ..default
    };
    for (kept, limit) in [
        (Kept::Dead, policy.deadline),
        (Kept::Closed, policy.unreachable),
        (Kept::None, policy.unreachable),
    ] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let url = format!("http://{address}");
        // Answers one request, and takes no other connection.
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            drop(listener);
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let answer = b"HTTP/1.1 200 OK\r\nMuster-API-Version: 1\r\nMuster-Min-CLI-Version: 0.1.0\r\nContent-Length: 2\r\n\r\n{}";
            stream.write_all(answer).unwrap();
            stream
        });
        let home = Home::new(&url);
        let _served = (kept != Kept::None).then(|| home.serve(options()));
        let client = |policy| match kept {
            Kept::None => direct(&url, policy),
            _ => home.client(&url, policy),
        };
        read(&client(patient()));
        let stream = server.join().unwrap();
        let _open = (kept == Kept::Dead).then_some(stream);
        // FORCING: in the case that failed, another test's server is given the freed port.
        let _other = (kept == Kept::None)
            .then(|| Keeping::on(address, |_, _| Reply::Answer(401, "{}".to_owned())));
        let began = Instant::now();
        let e = note(&client(policy)).unwrap_err();
        let took = began.elapsed();
        assert_eq!(e.exit_code(), ExitCode::Unreachable, "{kept:?}");
        let ClientError::Unreachable { deadline, .. } = &e else {
            panic!("{kept:?}: {e:?}");
        };
        assert_eq!(*deadline, limit, "{kept:?}");
        // It used that time, less the last pause.
        assert!(took + policy.backoff * 3 / 2 >= limit, "{kept:?}: {took:?}");
    }
}

#[test]
fn forced_old_a_helper_that_cant_connect() {
    let mut server = Keeping::start(|_, _| ok(r#"{"a":1}"#));
    let home = Home::new(&server.url());
    server.stop();
    // FORCING: another test's server is given the freed port.
    let _other = Keeping::on(server.address, |_, _| Reply::Answer(401, "{}".to_owned()));
    let running = home.serve(options());
    let policy = Policy {
        deadline: Duration::from_millis(400),
        unreachable: Duration::from_millis(400),
        ..Policy::default()
    };
    let error = |client: Client| {
        let e = client.read::<Value>("/ready", &[]).unwrap_err();
        crate::error::CliError::from(e).problem()
    };
    let through = error(home.client(&server.url(), policy));
    assert_eq!(through, error(direct(&server.url(), policy)));
    ends(running);
}
