//! `muster-ui needs-you` on a pseudo-terminal of its own, against a stub server: the records
//! follow what the server says, and a signal takes them away with the program (GitHub #1001).

use std::fs::{File, OpenOptions};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::process::ExitStatusExt as _;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};

/// The report that clears every record of the program's.
const CLEAR_ALL: &str = "\x1b]7501;app=muster:id=muster:state=clear\x1b\\";

/// What the server answers: its tasks and its checks, as a test sets them.
type Board = Arc<Mutex<(Value, Value)>>;

struct Run {
    child: Child,
    master: File,
    out: Arc<Mutex<Vec<u8>>>,
    /// Kept open, so that what the program wrote last can still be read once it has ended.
    _slave: File,
    _dir: tempfile::TempDir,
}

impl Run {
    fn start(board: &Board) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let served = Arc::clone(board);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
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
            .args(["needs-you", "--every", "1s"])
            .stdin(stdio())
            .stdout(stdio())
            .stderr(stdio())
            .spawn()
            .unwrap();
        Self {
            child,
            master,
            out: Arc::default(),
            _slave: slave,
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

    /// Sends SIGTERM and answers the signal the program ended by.
    fn end(&mut self) -> Option<i32> {
        kill_process(Pid::from_child(&self.child), Signal::TERM).unwrap();
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.signal();
            }
            assert!(Instant::now() < end, "SIGTERM didn't end it");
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

    let mut left = tasks();
    left.retain(|t| t["id"] != "mus-61");
    *board.lock().unwrap() = (json!(left), json!([]));
    run.until(&over("task/mus-61"));
    run.until(&over("health/hourly_export"));
    let sent = run.sent();
    assert!(!sent.contains(&over("task/uwb-142")), "{sent:?}");
    assert_eq!(sent.matches(&waits("uwb-142")).count(), 1, "{sent:?}");

    assert_eq!(run.end(), Some(Signal::TERM.as_raw()));
    let end = Instant::now() + Duration::from_secs(30);
    while !run.sent().ends_with(CLEAR_ALL) {
        assert!(Instant::now() < end, "{:?}", run.sent());
        thread::sleep(Duration::from_millis(5));
    }
}

/// A pane that takes nothing holds the program in a write: a signal still ends it.
#[test]
fn a_stalled_pane_doesnt_keep_a_signal_from_ending_it() {
    let one = tasks().into_iter().find(|t| t["id"] == "mus-61").unwrap();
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
    thread::sleep(Duration::from_secs(2));
    assert_eq!(run.end(), Some(Signal::TERM.as_raw()));
}
