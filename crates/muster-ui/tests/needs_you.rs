//! `muster-ui needs-you` on a pseudo-terminal of its own, against a stub server: the records
//! follow what the server says, and a signal takes them away with the program (GitHub #1001).

use std::fs::{File, OpenOptions};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::process::ExitStatusExt as _;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};

/// The report that clears every record.
const CLEAR_ALL: &str = "\x1b]7501;app=muster:state=clear\x1b\\";

/// What the server answers: its tasks and its checks, as a test sets them. With no tasks at all
/// (`null`) it is away: a 503.
type Board = Arc<Mutex<(Value, Value)>>;

struct Run {
    child: Child,
    master: File,
    out: Arc<Mutex<Vec<u8>>>,
    /// How many requests the server has had.
    asked: Arc<AtomicUsize>,
    /// Kept open, so that what the program wrote last can still be read once it has ended.
    slave: File,
    _dir: tempfile::TempDir,
}

impl Run {
    fn start(board: &Board) -> Self {
        Self::start_every(board, "1s")
    }

    fn start_every(board: &Board, every: &str) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let served = Arc::clone(board);
        let asked = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&asked);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                counted.fetch_add(1, Ordering::Relaxed);
                let _ = answer(stream, &served);
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("muster");
        std::fs::create_dir(&conf).unwrap();
        let config = format!("server = \"{url}\"\nmachine = \"mac\"\n");
        std::fs::write(conf.join("config.toml"), config).unwrap();
        let token = conf.join("token");
        std::fs::write(&token, "stub-token\n").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();

        let (master, slave) = pty();
        let stdio = || Stdio::from(slave.try_clone().unwrap());
        let child = Command::new(env!("CARGO_BIN_EXE_muster-ui"))
            .env_clear()
            .env("XDG_CONFIG_HOME", dir.path())
            .args(["needs-you", "--every", every])
            .stdin(stdio())
            .stdout(stdio())
            .stderr(stdio())
            .spawn()
            .unwrap();
        Self {
            child,
            master,
            out: Arc::default(),
            asked,
            slave,
            _dir: dir,
        }
    }

    /// Reads what the program writes from now on.
    fn read(self) -> Self {
        let mut from = self.master.try_clone().unwrap();
        let out = Arc::clone(&self.out);
        thread::spawn(move || {
            let mut buf = [0_u8; 4096];
            while let Ok(n @ 1..) = from.read(&mut buf) {
                out.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        self
    }

    fn sent(&self) -> String {
        String::from_utf8_lossy(&self.out.lock().unwrap()).into_owned()
    }

    fn until(&self, what: &str) {
        let end = Instant::now() + Duration::from_secs(30);
        while !self.sent().contains(what) {
            assert!(Instant::now() < end, "no {what:?} in {:?}", self.sent());
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn count(&self, what: &str) -> usize {
        self.sent().matches(what).count()
    }

    /// Waits until the program has asked the server nothing, and sent the pane nothing, for
    /// 2 s.
    fn until_quiet(&self) {
        let now = || {
            let sent = self.out.lock().unwrap().len();
            (self.asked.load(Ordering::Relaxed), sent)
        };
        let end = Instant::now() + Duration::from_secs(60);
        let (mut last, mut since) = (now(), Instant::now());
        while since.elapsed() < Duration::from_secs(2) {
            assert!(Instant::now() < end, "it goes on: {:?}", self.sent());
            thread::sleep(Duration::from_millis(5));
            if now() != last {
                (last, since) = (now(), Instant::now());
            }
        }
    }

    /// Waits until the last thing sent is that every record is cleared.
    fn until_all_cleared(&self) {
        let end = Instant::now() + Duration::from_secs(30);
        while !self.sent().ends_with(CLEAR_ALL) {
            assert!(Instant::now() < end, "{:?}", self.sent());
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Waits until the pane, which nothing reads, has had no room for half a second: the
    /// program is held in a write.
    fn until_full(&self) {
        let end = Instant::now() + Duration::from_secs(30);
        let mut full = Instant::now();
        while full.elapsed() < Duration::from_millis(500) {
            let mut room = [PollFd::new(&self.slave, PollFlags::OUT)];
            if poll(&mut room, Some(&Timespec::default())) != Ok(0) {
                full = Instant::now();
            }
            assert!(Instant::now() < end, "the pane still has room");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Sends `signal` and answers the signal the program ended by.
    fn end(&mut self, signal: Signal) -> Option<i32> {
        kill_process(Pid::from_child(&self.child), signal).unwrap();
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.signal();
            }
            assert!(Instant::now() < end, "{signal:?} didn't end it");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A pseudo-terminal: its terminal end and its program end.
fn pty() -> (File, File) {
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};

    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC).unwrap();
    grantpt(&master).unwrap();
    unlockpt(&master).unwrap();
    let name = ptsname(&master, Vec::new()).unwrap();
    let slave = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(i32::try_from(OpenptFlags::NOCTTY.bits()).unwrap())
        .open(name.to_str().unwrap())
        .unwrap();
    (File::from(master), slave)
}

fn answer(mut stream: TcpStream, board: &Board) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    let mut header = String::new();
    while reader.read_line(&mut header)? > 0 && !header.trim_end().is_empty() {
        header.clear();
    }
    let (tasks, checks) = board.lock().unwrap().clone();
    if tasks.is_null() {
        return stream.write_all(
            b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        );
    }
    let body = if request.starts_with("GET /v1/doctor ") {
        json!({ "checks": checks })
    } else {
        assert!(request.starts_with("GET /v1/tasks?"), "{request}");
        json!({ "tasks": tasks })
    }
    .to_string();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nMuster-API-Version: 1\r\nMuster-Min-CLI-Version: 0.1.0\r\n\r\n{body}",
        body.len()
    )
}

/// The fixture's tasks: mus-61 and uwb-142 wait on a person.
fn tasks() -> Vec<Value> {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/needs-you.json")).unwrap();
    fixture["tasks"].as_array().unwrap().clone()
}

#[test]
fn the_records_follow_the_server_and_go_with_the_program() {
    let failed = json!([{"check": "hourly_export", "level": "fail", "detail": "7 h old"}]);
    let board: Board = Arc::new(Mutex::new((json!(tasks()), failed)));
    let mut run = Run::start(&board).read();
    let waits =
        |id| format!("\x1b]7501;app=muster:id=muster/task/{id}:state=blocked:kind=question:");
    let over = |id| format!("\x1b]7501;app=muster:id=muster/{id}:state=clear\x1b\\");
    run.until(&waits("mus-61"));
    run.until(&waits("uwb-142"));
    run.until("\x1b]7501;app=muster:id=muster/health/hourly_export:state=error:");
    let sent = run.sent();
    assert!(
        sent.starts_with(CLEAR_ALL),
        "a killed run's go first: {sent:?}"
    );

    // The program's own record, told as news: the one that Rex notifies for.
    let news = "\x1b]7501;app=muster:state=idle\x1b\\\x1b]7501;app=muster:state=error:title=";
    run.until(news);

    let mut left = tasks();
    left.retain(|t| t["id"] != "mus-61");
    *board.lock().unwrap() = (json!(left), json!([]));
    run.until(&over("task/mus-61"));
    run.until(&over("health/hourly_export"));
    let sent = run.sent();
    assert!(!sent.contains(&over("task/uwb-142")), "{sent:?}");
    assert_eq!(sent.matches(&waits("uwb-142")).count(), 1, "{sent:?}");

    // Said once, when there is nothing left, and not again at each poll.
    let calm = "nothing needs you; asking every 1 second\r\n";
    assert_eq!(run.count(calm), 0, "{:?}", run.sent());
    *board.lock().unwrap() = (json!([]), json!([]));
    run.until(calm);
    thread::sleep(Duration::from_millis(2500));
    assert_eq!(run.count(calm), 1, "{:?}", run.sent());

    assert_eq!(run.end(Signal::TERM), Some(Signal::TERM.as_raw()));
    run.until_all_cleared();
}

/// No answer isn't calm: it says that nothing needs you once the server has said so.
#[test]
fn a_server_that_is_away_is_not_calm() {
    let board: Board = Arc::new(Mutex::new((Value::Null, Value::Null)));
    let run = Run::start(&board).read();
    // Two requests a poll: the fifth is the third poll's, after two that had no answer.
    let end = Instant::now() + Duration::from_secs(30);
    while run.asked.load(Ordering::Relaxed) < 5 {
        assert!(Instant::now() < end, "{:?}", run.sent());
        thread::sleep(Duration::from_millis(5));
    }
    let calm = "nothing needs you";
    assert_eq!(run.count(calm), 0, "{:?}", run.sent());
    *board.lock().unwrap() = (json!([]), json!([]));
    run.until(calm);
}

/// Ctrl-C and a closed terminal clear the records too, an `error` above all: a terminal keeps
/// that one after its program.
#[test]
fn every_signal_that_ends_it_clears_the_records() {
    for signal in [Signal::INT, Signal::HUP] {
        let board: Board = Arc::new(Mutex::new((json!(tasks()), json!([]))));
        let mut run = Run::start(&board).read();
        run.until("muster/task/mus-61:state=blocked");
        assert_eq!(run.end(signal), Some(signal.as_raw()));
        run.until_all_cleared();
    }
}

/// The prompt of the shell that suspended it dropped its `blocked` records: it tells them again
/// as soon as it goes on, not at its next poll.
#[test]
fn a_resumed_run_tells_its_records_again_at_once() {
    let board: Board = Arc::new(Mutex::new((json!(tasks()), json!([]))));
    let run = Run::start_every(&board, "1h").read();
    let waits = "muster/task/mus-61:state=blocked";
    // The last of the first poll's lines, so that it is waiting when it is stopped.
    run.until(waits);
    thread::sleep(Duration::from_millis(500));
    assert_eq!(run.count(waits), 1);
    let pid = Pid::from_child(&run.child);
    kill_process(pid, Signal::STOP).unwrap();
    kill_process(pid, Signal::CONT).unwrap();
    let end = Instant::now() + Duration::from_secs(30);
    while run.count(waits) < 2 {
        assert!(Instant::now() < end, "{:?}", run.sent());
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(run.count(CLEAR_ALL), 2, "{:?}", run.sent());
}

/// Resumes that come together are one poll and one report, not one each.
#[test]
fn old_copy_a_burst_of_resumes() {
    let board: Board = Arc::new(Mutex::new((json!(tasks()), json!([]))));
    let run = Run::start_every(&board, "1h").read();
    let waits = "muster/task/mus-61:state=blocked";
    run.until(waits);
    thread::sleep(Duration::from_millis(500));
    let pid = Pid::from_child(&run.child);
    let from = Instant::now();
    for _ in 0..20 {
        kill_process(pid, Signal::CONT).unwrap();
        thread::sleep(Duration::from_millis(2));
    }
    // The first poll's, the burst's, and one more for each 100 ms that a busy machine stretched
    // the burst by, and for the last of it.
    let most = 3 + usize::try_from(from.elapsed().as_millis() / 100).unwrap();
    // The burst's own report, however long its poll takes; then until nothing more comes, for
    // one too many to show.
    let end = Instant::now() + Duration::from_secs(60);
    while run.count(waits) < 2 {
        assert!(
            Instant::now() < end,
            "no report of the burst: {:?}",
            run.sent()
        );
        thread::sleep(Duration::from_millis(5));
    }
    run.until_quiet();
    let told = run.count(CLEAR_ALL);
    kill_process(pid, Signal::CONT).unwrap();
    thread::sleep(Duration::from_secs(2));
    assert!((2..=most).contains(&told), "{told}: {:?}", run.sent());
    assert_eq!(run.count(waits), told, "{:?}", run.sent());
}

/// Resumes that come together are one poll and one report, not one each.
#[test]
fn a_burst_of_resumes_is_one_poll() {
    let board: Board = Arc::new(Mutex::new((json!(tasks()), json!([]))));
    let run = Run::start_every(&board, "1h").read();
    let waits = "muster/task/mus-61:state=blocked";
    run.until(waits);
    thread::sleep(Duration::from_millis(500));
    let pid = Pid::from_child(&run.child);
    let from = Instant::now();
    for _ in 0..20 {
        kill_process(pid, Signal::CONT).unwrap();
        thread::sleep(Duration::from_millis(2));
    }
    // The first poll's, the burst's, and one more for each 100 ms that a busy machine stretched
    // the burst by, and for the last of it.
    let most = 3 + usize::try_from(from.elapsed().as_millis() / 100).unwrap();
    // The burst's own report, however long its poll takes; then until nothing more comes, for
    // one too many to show.
    let end = Instant::now() + Duration::from_secs(60);
    while run.count(waits) < 2 {
        assert!(
            Instant::now() < end,
            "no report of the burst: {:?}",
            run.sent()
        );
        thread::sleep(Duration::from_millis(5));
    }
    run.until_quiet();
    // Both counted in one read of the output, so that no report comes between them.
    let sent = run.sent();
    kill_process(pid, Signal::CONT).unwrap();
    thread::sleep(Duration::from_secs(2));
    let told = sent.matches(CLEAR_ALL).count();
    assert!((2..=most).contains(&told), "{told}: {sent:?}");
    assert_eq!(sent.matches(waits).count(), told, "{sent:?}");
}

/// A resume that comes during a poll gets one of its own: the prompt before it may have dropped
/// what that poll is about to tell.
#[test]
fn a_resume_during_a_poll_is_not_lost() {
    let board: Board = Arc::new(Mutex::new((json!(tasks()), json!([]))));
    let run = Run::start_every(&board, "1h").read();
    let waits = "muster/task/mus-61:state=blocked";
    run.until(waits);
    thread::sleep(Duration::from_millis(500));
    let pid = Pid::from_child(&run.child);
    let polled = run.asked.load(Ordering::Relaxed);
    // The server holds its answer to the first resume's poll until the second has come.
    let held = board.lock().unwrap();
    kill_process(pid, Signal::CONT).unwrap();
    let end = Instant::now() + Duration::from_secs(30);
    while run.asked.load(Ordering::Relaxed) == polled {
        assert!(Instant::now() < end, "it didn't poll");
        thread::sleep(Duration::from_millis(5));
    }
    kill_process(pid, Signal::CONT).unwrap();
    thread::sleep(Duration::from_millis(100));
    drop(held);
    while run.count(waits) < 3 {
        assert!(Instant::now() < end, "{:?}", run.sent());
        thread::sleep(Duration::from_millis(5));
    }
}

/// A pane that takes nothing holds the program in a write: a signal still ends it.
#[test]
fn a_stalled_pane_doesnt_keep_a_signal_from_ending_it() {
    // The fixture has a closed mus-61 too, which waits on nobody.
    let one = tasks()
        .into_iter()
        .find(|t| t["id"] == "mus-61" && t["blocked"]["on"] == "person")
        .unwrap();
    let many: Vec<Value> = (1..=60)
        .map(|n| {
            let mut task = one.clone();
            task["id"] = json!(format!("app-{n}"));
            task["blocked"]["reason"] = json!("🦀".repeat(200));
            task
        })
        .collect();
    let board: Board = Arc::new(Mutex::new((json!(many), json!([]))));
    let mut run = Run::start(&board);
    // Its first bytes say that it hears signals; then it is left to fill the pane.
    let mut first = [0_u8; 8];
    run.master.read_exact(&mut first).unwrap();
    run.until_full();
    assert_eq!(run.end(Signal::TERM), Some(Signal::TERM.as_raw()));
    // It was held in the middle of its reports, or this proves nothing.
    let run = run.read();
    run.until("muster/task/app-1:state=blocked");
    assert_eq!(run.count("muster/task/app-60:"), 0, "{:?}", run.sent());
}
