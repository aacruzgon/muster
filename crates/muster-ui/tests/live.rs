//! The live view, run on a pseudo-terminal of its own against a stub server: what it does
//! while the server is gone, and that `q` and the signals end it whatever it is busy with
//! (GitHub #707).

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, Signal, kill_process};
use rustix::termios::{LocalModes, Winsize};
use serde_json::{Value, json};

/// The end of what giving the pane back writes: the alternate screen left.
const LEFT: &[u8] = b"\x1b[?1049l";

/// The first start-up query the view writes, once it hears its signals.
const PROBE: &[u8] = b"\x1b[?1016$p";

/// The size most runs have.
const PANE: (u16, u16) = (120, 40);

/// The end of each frame: the synchronized update closed, and where the cursor is, asked.
const FRAME_END: &[u8] = b"\x1b[?2026l\x1b[6n";

/// The start of each frame: a synchronized update opened.
const FRAME_START: &[u8] = b"\x1b[?2026h";

/// The most bytes a pane may have to take before the view sees any room. Linux makes it about
/// 4 kB at a time, not at each read; this is twice that, for a busy machine's delays.
const A_ROOMFUL: usize = 8192;

/// Where the cursor is, asked.
const ASKED: &[u8] = b"\x1b[6n";

/// The keys of an image sent as a temporary file, and of one sent inline.
const FILE_IMAGE: &[u8] = b",t=t;";
const INLINE_IMAGE: &[u8] = b",t=d,o=z,";

/// A server that answers the view's reads with an empty board, until it is down: then it
/// closes each connection without an answer, as a proxy whose upstream is gone does.
struct Server {
    url: String,
    down: Arc<AtomicBool>,
    connections: Arc<AtomicUsize>,
    /// The `GET /v1/status` answered: one a poll.
    #[cfg(target_os = "linux")]
    polls: Arc<AtomicUsize>,
    inbox: Arc<Mutex<Inbox>>,
}

/// Your inbox as the server has it, none at all until a test gives it one.
#[derive(Default)]
struct Inbox {
    /// Every notice, oldest first.
    notices: Vec<Value>,
    /// Your read position.
    read: u64,
    /// The server refuses to move it.
    refuses: bool,
    /// No poll is answered once the position has moved, until this is unset.
    holds_polls: bool,
    /// Each request about it: its first line, its headers in lower case, and its body.
    seen: Vec<(String, String, String)>,
}

impl Inbox {
    /// Answers `method` on `path` with `query`, or none for a path that isn't the inbox's.
    fn answer(&mut self, method: &str, path: &str, query: &str, body: &str) -> Option<Value> {
        match (method, path) {
            _ if self.notices.is_empty() => None,
            ("GET", "/v1/inbox") => {
                let after = query.strip_prefix("after=").and_then(|n| n.parse().ok());
                let after = after.unwrap_or(self.read);
                let newer = |n: &&Value| n["number"].as_u64().is_some_and(|n| n > after);
                let notices: Vec<&Value> = self.notices.iter().filter(newer).collect();
                Some(json!({ "notices": notices, "read": self.read, "more": false }))
            }
            ("POST", "/v1/inbox/read") if !self.refuses => {
                let body: Value = serde_json::from_str(body).expect("JSON");
                self.read = self.read.max(body["through"].as_u64().expect("a number"));
                Some(json!({ "read": self.read }))
            }
            _ => None,
        }
    }
}

impl Server {
    /// The server with the fixture's board and your unread notices.
    fn with_inbox() -> Self {
        let server = Self::busy();
        let fixture: Value =
            serde_json::from_str(include_str!("fixtures/since-you-left.json")).unwrap();
        let page = &fixture["you"]["inbox"]["answered"];
        {
            let mut inbox = server.inbox();
            inbox
                .notices
                .clone_from(page["notices"].as_array().unwrap());
            inbox.read = page["read"].as_u64().unwrap();
        }
        server
    }

    fn inbox(&self) -> MutexGuard<'_, Inbox> {
        self.inbox.lock().expect("not poisoned")
    }

    fn start() -> Self {
        Self::with(false, 0)
    }

    /// The server with `metrics` bytes of metrics, which every snapshot holds: a poll
    /// that is kept shows in the view's memory.
    #[cfg(target_os = "linux")]
    fn heavy(metrics: usize) -> Self {
        Self::with(false, metrics)
    }

    /// The server with the fixture's tasks on its board, which the view draws marks for,
    /// sent as images where the pane takes them.
    fn busy() -> Self {
        Self::with(true, 0)
    }

    fn with(tasks: bool, metrics: usize) -> Self {
        let fixture: Value = serde_json::from_str(include_str!("fixtures/needs-you.json")).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let down = Arc::new(AtomicBool::new(false));
        let connections = Arc::new(AtomicUsize::new(0));
        let polls = Arc::new(AtomicUsize::new(0));
        let (gone, seen) = (Arc::clone(&down), Arc::clone(&connections));
        let asked = Arc::clone(&polls);
        let inbox = Arc::<Mutex<Inbox>>::default();
        let yours = Arc::clone(&inbox);
        // Comment lines, which the view reads past: as heavy as they are, they say nothing.
        let metrics = "# nothing to see\n".repeat(metrics / 17);
        let (fixture, metrics) = (Arc::new(fixture), Arc::new(metrics));
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                seen.fetch_add(1, Ordering::SeqCst);
                if gone.load(Ordering::SeqCst) {
                    continue;
                }
                let (fixture, metrics) = (Arc::clone(&fixture), Arc::clone(&metrics));
                let (asked, yours) = (Arc::clone(&asked), Arc::clone(&yours));
                // On its own, so that a poll held up holds up nothing else.
                thread::spawn(move || {
                    let _ = answer(stream, &fixture, tasks, &metrics, &asked, &yours);
                });
            }
        });
        Self {
            url,
            down,
            connections,
            #[cfg(target_os = "linux")]
            polls,
            inbox,
        }
    }
}

/// Answers one request: `inbox`'s own, and to a `GET` an empty board (the fixture's, with
/// `tasks`), the fixture's status and doctor, `metrics` when there are any, and "not found"
/// for what the view can do without.
fn answer(
    stream: TcpStream,
    fixture: &Value,
    tasks: bool,
    metrics: &str,
    polls: &AtomicUsize,
    inbox: &Mutex<Inbox>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    let mut headers = String::new();
    while reader.read_line(&mut headers)? > 0 && !headers.ends_with("\r\n\r\n") {
        if headers == "\r\n" {
            break;
        }
    }
    let headers = headers.to_lowercase();
    let length = headers
        .lines()
        .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok());
    let mut sent = vec![0_u8; length.unwrap_or(0)];
    reader.read_exact(&mut sent)?;
    let sent = String::from_utf8_lossy(&sent).into_owned();
    let mut words = request.split_whitespace();
    let method = words.next().unwrap_or_default();
    let target = words.next().unwrap_or_default();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path == "/v1/status" {
        polls.fetch_add(1, Ordering::SeqCst);
        let held = || {
            let inbox = inbox.lock().expect("not poisoned");
            inbox.holds_polls
                && inbox
                    .seen
                    .iter()
                    .any(|(first, ..)| first.starts_with("POST"))
        };
        while held() {
            thread::sleep(Duration::from_millis(5));
        }
    }
    let yours = {
        let mut inbox = inbox.lock().expect("not poisoned");
        if path.starts_with("/v1/inbox") {
            let seen = (request.clone(), headers, sent.clone());
            inbox.seen.push(seen);
        }
        inbox.answer(method, path, query, &sent)
    };
    if let Some(yours) = yours {
        return reply(stream, "200 OK", "application/json", &yours.to_string());
    }
    if path == "/metrics" && !metrics.is_empty() {
        return reply(stream, "200 OK", "text/plain", metrics);
    }
    let body = match path {
        "/v1/status" => Some(fixture["status"].clone()),
        "/v1/projects" => Some(json!({ "projects": [] })),
        "/v1/tasks" if tasks => Some(json!({ "tasks": fixture["tasks"] })),
        "/v1/tasks" | "/v1/ready" => Some(json!({ "tasks": [] })),
        "/v1/doctor" => Some(fixture["doctor"].clone()),
        _ => path.strip_prefix("/v1/tasks/").and_then(|id| {
            let details = fixture["details"].as_array()?;
            details.iter().find(|d| d["task"]["id"] == id).cloned()
        }),
    };
    let (status, content, body) = body.map_or_else(
        || {
            let problem = muster_api::Problem::new(muster_core::ExitCode::NotFound, "not here")
                .expect("a problem");
            let text = serde_json::to_string(&problem).expect("JSON");
            ("404 Not Found", "application/problem+json", text)
        },
        |body| ("200 OK", "application/json", body.to_string()),
    );
    reply(stream, status, content, &body)
}

/// Writes one answer and leaves the connection to close.
fn reply(mut stream: TcpStream, status: &str, content: &str, body: &str) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: {content}\r\n\
         Content-Length: {}\r\nMuster-API-Version: 1\r\nMuster-Min-CLI-Version: 0.1.0\r\n\r\n{body}",
        body.len()
    )
}

/// `muster-ui` on a pseudo-terminal.
struct View {
    child: Child,
    /// The terminal's end: what is written here is what the view reads.
    master: File,
    /// The view's end, held so its line discipline can be read after it has gone.
    slave: File,
    /// Everything the view has written, while [`View::read`] runs.
    out: Arc<Mutex<Vec<u8>>>,
    /// How the pane takes it.
    taking: Arc<Taking>,
    /// The view's configuration, and its temporary directory, `tmp` in it.
    dir: tempfile::TempDir,
}

/// How the test's end of the pane takes what the view writes, once [`View::read`] runs.
#[derive(Default)]
struct Taking {
    /// Nothing is read.
    stalled: AtomicBool,
    pause_once: AtomicBool,
    /// What is read isn't answered: the frames' cursor reports are lost.
    mute: AtomicBool,
    /// How long the pane takes to parse a frame, in milliseconds; it parses one at a time.
    parse: AtomicU64,
    /// The frames read and not parsed yet, and the most there have been.
    unparsed: AtomicUsize,
    most_unparsed: AtomicUsize,
    /// Bytes read a second, or 0 for as fast as they come.
    rate: AtomicUsize,
    /// The longest the pane took over [`A_ROOMFUL`] while there was more to take, in
    /// milliseconds.
    slowest: AtomicU64,
    /// The view is done with, and so is its reader.
    over: AtomicBool,
}

impl View {
    /// Starts the view on a pane of `size` cells against `server`, polling every second.
    /// Nothing reads what it writes until [`View::read`].
    fn start(server: &Server, size: (u16, u16)) -> Self {
        Self::start_with(server, pty(size), &["--images", "off"])
    }

    /// Starts the view on `pane` with `args`.
    fn start_with(server: &Server, pane: (File, File), args: &[&str]) -> Self {
        Self::start_env(server, pane, args, &[])
    }

    /// Starts the view on `pane` with `args`, and `envs` set in its environment.
    fn start_env(
        server: &Server,
        (master, slave): (File, File),
        args: &[&str],
        envs: &[(&str, &Path)],
    ) -> Self {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let conf = dir.path().join("muster");
        std::fs::create_dir(&conf).expect("made");
        let config = format!("server = \"{}\"\nmachine = \"mac\"\n", server.url);
        std::fs::write(conf.join("config.toml"), config).expect("written");
        let token = conf.join("token");
        std::fs::write(&token, "stub-token\n").expect("written");
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).expect("set");
        let tmp = dir.path().join("tmp");
        std::fs::create_dir(&tmp).expect("made");

        let stdio = || Stdio::from(slave.try_clone().expect("cloned"));
        let child = Command::new(env!("CARGO_BIN_EXE_muster-ui"))
            .env_clear()
            .env("XDG_CONFIG_HOME", dir.path())
            .env("HOME", dir.path())
            .env("TMPDIR", tmp)
            .args(["--every", "1s", "--theme", "dark"])
            .args(args)
            .envs(envs.iter().copied())
            .stdin(stdio())
            .stdout(stdio())
            .stderr(stdio())
            .spawn()
            .expect("muster-ui starts");
        Self {
            child,
            master,
            slave,
            out: Arc::default(),
            taking: Arc::default(),
            dir,
        }
    }

    /// Answers the view's graphics query ahead of time, as a pane that draws images does.
    fn offers_images(mut self) -> Self {
        self.master
            .write_all(b"\x1b_Gi=31;OK\x1b\\\x1b[?62c")
            .expect("written");
        self
    }

    /// The temporary image files left in the view's temporary directory.
    fn images_left(&self) -> usize {
        std::fs::read_dir(self.dir.path().join("tmp"))
            .expect("the directory")
            .count()
    }

    /// Reads what the view writes from now on, as [`Taking`] says, answering each frame's
    /// cursor report.
    fn read(self) -> Self {
        let mut from = self.master.try_clone().expect("cloned");
        let mut to = self.master.try_clone().expect("cloned");
        let out = Arc::clone(&self.out);
        let taking = Arc::clone(&self.taking);
        // An answer's write blocks while the pty's input is full, as it is in a flood, so
        // it has a thread of its own: a reader held in it would read nothing further.
        let (answer, answers) = mpsc::channel::<(String, bool)>();
        let parsing = Arc::clone(&self.taking);
        thread::spawn(move || {
            for (cell, whole) in answers {
                if whole {
                    thread::sleep(Duration::from_millis(parsing.parse.load(Ordering::SeqCst)));
                    parsing.unparsed.fetch_sub(1, Ordering::SeqCst);
                }
                if to.write_all(format!("\x1b[{cell}R").as_bytes()).is_err() {
                    return;
                }
            }
        });
        thread::spawn(move || {
            let mut buf = vec![0_u8; 65536];
            // What has been read of a frame whose end is still to come.
            let mut frame = Vec::new();
            let wait = Timespec {
                tv_sec: 0,
                tv_nsec: 10_000_000,
            };
            // When it took what, as far back as the last [`A_ROOMFUL`], or since there was
            // nothing to take.
            let mut took = VecDeque::from([(Instant::now(), 0)]);
            while !taking.over.load(Ordering::SeqCst) {
                if taking.pause_once.swap(false, Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(1200));
                }
                if taking.stalled.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                let quiet = poll(&mut [PollFd::new(&from, PollFlags::IN)], Some(&wait)) == Ok(0);
                let over = took[0].0.elapsed().as_millis();
                let over = u64::try_from(over).unwrap_or(u64::MAX);
                taking.slowest.fetch_max(over, Ordering::SeqCst);
                if quiet {
                    took = VecDeque::from([(Instant::now(), 0)]);
                    continue;
                }
                let rate = taking.rate.load(Ordering::SeqCst);
                let most = if rate == 0 { buf.len() } else { rate / 20 };
                let n = match from.read(&mut buf[..most]) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => n,
                };
                took.push_back((Instant::now(), n));
                while took.iter().skip(2).map(|(_, n)| n).sum::<usize>() >= A_ROOMFUL {
                    took.pop_front();
                }
                let chunk = &buf[..n];
                out.lock().expect("not poisoned").extend_from_slice(chunk);
                frame.extend_from_slice(chunk);
                while let Some(end) = find(&frame, ASKED) {
                    let sent: Vec<u8> = frame.drain(..end + ASKED.len()).collect();
                    // Else only the cursor is asked for, which takes no time.
                    let whole = sent.ends_with(FRAME_END);
                    if !taking.mute.load(Ordering::SeqCst) {
                        if whole {
                            let behind = taking.unparsed.fetch_add(1, Ordering::SeqCst) + 1;
                            taking.most_unparsed.fetch_max(behind, Ordering::SeqCst);
                        }
                        let _ = answer.send((cursor(&sent), whole));
                    }
                }
                if rate > 0 {
                    thread::sleep(Duration::from_millis(50));
                }
            }
        });
        self
    }

    /// What the view has written.
    fn out(&self) -> MutexGuard<'_, Vec<u8>> {
        self.out.lock().expect("not poisoned")
    }

    fn written(&self, bytes: &[u8]) -> bool {
        contains(&self.out(), bytes)
    }

    /// Waits until the screen holds `text`.
    fn shows(&self, text: &str, within: Duration) {
        let end = Instant::now() + within;
        loop {
            let screen = screen(&self.out(), PANE);
            if screen.contains(text) {
                return;
            }
            assert!(
                Instant::now() < end,
                "no {text:?} within {within:?}:\n{screen}"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Waits until the view has written the start-up queries.
    fn probed(&self) {
        until("the view wrote nothing", || self.written(PROBE));
    }

    /// Makes the pane `size` cells, which the view sees at its next tick and answers with
    /// a whole frame.
    fn resize(&self, size: (u16, u16)) {
        rustix::termios::tcsetwinsize(&self.slave, winsize(size)).expect("resized");
    }

    /// Reads until the view has drawn the board with its images, then takes nothing more
    /// and resizes the pane, which leaves the view writing a whole frame, far more than a
    /// pseudo-terminal holds unread, if it wasn't in the middle of one. (The first frame
    /// won't do: drawn before the server answers, it has no image and is small.)
    fn stall_in_a_whole_frame(&self) {
        until("no image was drawn", || self.written(FILE_IMAGE));
        self.taking.stalled.store(true, Ordering::SeqCst);
        self.resize((590, 290));
        // Full for a while: the view waits for room in the middle of a write.
        let mut full = Instant::now();
        until("no write was held up", || {
            let mut room = [PollFd::new(&self.slave, PollFlags::OUT)];
            if poll(&mut room, Some(&Timespec::default())) != Ok(0) {
                full = Instant::now();
            }
            full.elapsed() >= Duration::from_millis(500)
        });
        assert!(self.images_left() > 0, "no image's file waits");
    }

    /// The view's resident memory, in bytes.
    #[cfg(target_os = "linux")]
    fn resident(&self) -> usize {
        let status = std::fs::read_to_string(format!("/proc/{}/status", self.child.id()))
            .expect("the view runs");
        let line = status.lines().find_map(|l| l.strip_prefix("VmRSS:"));
        let kib = line.and_then(|l| l.split_whitespace().next()?.parse::<usize>().ok());
        kib.expect("its resident size") * 1024
    }

    /// The processor time the view has had, all its threads together.
    #[cfg(target_os = "linux")]
    fn processor_time(&self) -> Duration {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", self.child.id()))
            .expect("the view runs");
        // After the name, which may hold spaces: user and system time are the 12th and
        // 13th fields, in the kernel's hundredths of a second.
        let (_, fields) = stat.rsplit_once(')').expect("a name");
        let ticks: u64 = fields
            .split_whitespace()
            .skip(11)
            .take(2)
            .map(|t| t.parse::<u64>().expect("a count"))
            .sum();
        Duration::from_millis(ticks * 10)
    }

    fn signal(&self, signal: Signal) {
        kill_process(Pid::from_child(&self.child), signal).expect("signalled");
    }

    fn key(&mut self, key: u8) {
        self.master.write_all(&[key]).expect("written");
    }

    /// Clicks where the screen has `text`, the first place it does.
    fn click(&mut self, text: &str) {
        self.click_after("", text);
    }

    /// Clicks on `text` after `before` on the same row, the first place the screen has them.
    fn click_after(&mut self, before: &str, text: &str) {
        let screen = screen(&self.out(), PANE);
        let place = screen.lines().enumerate().find_map(|(y, line)| {
            let from = line.find(before)?;
            let x = from + line[from..].find(text)?;
            Some((line[..x].chars().count() + 1, y + 1))
        });
        let (x, y) = place.unwrap_or_else(|| panic!("no {text:?} to click:\n{screen}"));
        let click = format!("\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m");
        self.master.write_all(click.as_bytes()).expect("written");
    }

    /// How the view ended, which it must within `within`.
    fn ended(&mut self, within: Duration, what: &str) -> ExitStatus {
        let end = Instant::now() + within;
        loop {
            if let Some(status) = self.child.try_wait().expect("waited") {
                return status;
            }
            assert!(
                Instant::now() < end,
                "{what}: still running after {within:?}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Whether the pane's line discipline is as it was before the view took it.
    fn line_discipline_restored(&self) -> bool {
        rustix::termios::tcgetattr(&self.slave)
            .expect("the pane's modes")
            .local_modes
            .contains(LocalModes::ICANON | LocalModes::ECHO)
    }

    /// That the view gave the pane back, its last writes included.
    fn gave_the_pane_back(&self) {
        assert!(self.line_discipline_restored(), "the pane is still raw");
        until("the alternate screen was not left", || self.written(LEFT));
    }
}

impl Drop for View {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.taking.over.store(true, Ordering::SeqCst);
    }
}

/// A pseudo-terminal of `size` cells: its terminal end and its program end.
fn pty((cols, rows): (u16, u16)) -> (File, File) {
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};

    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("a pseudo-terminal");
    rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC).expect("set");
    grantpt(&master).expect("granted");
    unlockpt(&master).expect("unlocked");
    let name = ptsname(&master, Vec::new()).expect("a name");
    let noctty = i32::try_from(OpenptFlags::NOCTTY.bits()).expect("a flag");
    let slave = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(noctty)
        .open(name.to_str().expect("UTF-8"))
        .expect("the program end");
    rustix::termios::tcsetwinsize(&slave, winsize((cols, rows))).expect("sized");
    (File::from(master), slave)
}

/// A pane of `size` cells, each 14 by 28 pixels.
fn winsize((cols, rows): (u16, u16)) -> Winsize {
    Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: cols.saturating_mul(14),
        ws_ypixel: rows.saturating_mul(28),
    }
}

fn contains(bytes: &[u8], part: &[u8]) -> bool {
    find(bytes, part).is_some()
}

fn find(bytes: &[u8], part: &[u8]) -> Option<usize> {
    bytes.windows(part.len()).position(|w| w == part)
}

/// Where what was `sent` last moved the cursor, as a report says it.
fn cursor(sent: &[u8]) -> String {
    let text = String::from_utf8_lossy(sent);
    let (before, _) = text.rsplit_once('H').expect("a move");
    let (_, cell) = before.rsplit_once("\x1b[").expect("a move");
    cell.to_owned()
}

/// Waits until `done`, and fails with `what` if it isn't within half a minute: far longer
/// than any of this takes, so a busy machine doesn't fail it.
fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < end, "{what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// The screen after `bytes`, from the cursor moves and text the view writes; styles and
/// other sequences are skipped.
fn screen(bytes: &[u8], (cols, rows): (u16, u16)) -> String {
    let mut cells = vec![vec![' '; usize::from(cols)]; usize::from(rows)];
    let (mut row, mut col) = (0, 0);
    let text = String::from_utf8_lossy(bytes);
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            if !c.is_control() {
                if let Some(cell) = cells.get_mut(row).and_then(|r| r.get_mut(col)) {
                    *cell = c;
                }
                col += 1;
            }
            continue;
        }
        match chars.next() {
            Some('[') => {
                let mut body = String::new();
                for c in chars.by_ref() {
                    if ('\x40'..='\x7e').contains(&c) {
                        if c == 'H' {
                            let mut at = body.split(';').map(|n| n.parse().unwrap_or(1_usize));
                            row = at.next().unwrap_or(1).saturating_sub(1);
                            col = at.next().unwrap_or(1).saturating_sub(1);
                        }
                        break;
                    }
                    body.push(c);
                }
            }
            // OSC and APC, to their string terminator.
            Some(']' | '_') => while chars.next().is_some_and(|c| c != '\x1b' && c != '\x07') {},
            _ => {}
        }
    }
    let lines: Vec<String> = cells.into_iter().map(|r| r.into_iter().collect()).collect();
    lines.join("\n")
}

/// The server goes away and comes back. The view says it can't vouch, asks much less
/// often than the once a second it polls, recovers by itself, and `q` still ends it.
#[test]
fn a_server_that_goes_away_is_said_asked_less_often_and_found_again() {
    let server = Server::start();
    let mut view = View::start(&server, PANE).read();
    view.shows("● live", Duration::from_secs(30));

    server.down.store(true, Ordering::SeqCst);
    let before = server.connections.load(Ordering::SeqCst);
    let window = Duration::from_secs(12);
    thread::sleep(window);
    let tried = server.connections.load(Ordering::SeqCst) - before;
    view.shows("can't vouch", Duration::from_secs(10));
    // About three polls in that time, each of some ten tries. A poll a second, each
    // trying every 100 ms for its whole deadline, made over a hundred.
    assert!(
        (1..=60).contains(&tried),
        "{tried} connections in {window:?} with the server gone"
    );

    server.down.store(false, Ordering::SeqCst);
    view.shows("● live", Duration::from_secs(40));
    view.key(b'q');
    let status = view.ended(Duration::from_secs(30), "q");
    assert!(status.success(), "{status:?}");
    view.gave_the_pane_back();
}

/// SIGTERM, SIGINT and SIGHUP end the view while the server is gone and a poll is in
/// flight, as they would have ended any program, with the pane given back.
#[test]
fn each_signal_ends_it_and_gives_the_pane_back() {
    let server = Server::start();
    server.down.store(true, Ordering::SeqCst);
    for signal in [Signal::TERM, Signal::INT, Signal::HUP] {
        let mut view = View::start(&server, PANE).read();
        view.shows("can't vouch", Duration::from_secs(30));
        view.signal(signal);
        let status = view.ended(Duration::from_secs(3), "a signal");
        assert_eq!(status.signal(), Some(signal.as_raw()), "{status:?}");
        view.gave_the_pane_back();
    }
}

/// A pane whose reply to a frame is late or lost doesn't hold up the keys: each used to
/// wait two seconds for it (GitHub #824). The fastest of as many tries as it takes: a loaded
/// machine only ever makes one slower, and a view that waits for the reply makes them all slow.
#[test]
fn a_lost_reply_doesnt_hold_up_a_switch_of_screens() {
    const LIMIT: Duration = Duration::from_millis(1500);
    let server = Server::busy();
    let mut view = View::start(&server, PANE).read();
    view.shows("● live", Duration::from_secs(30));
    let drawn = |view: &View| {
        let before = view.out().len();
        until("no frame was drawn", || {
            contains(&view.out()[before..], b"\x1b[6n")
        });
    };
    let mut fastest = Duration::MAX;
    for _ in 0..20 {
        view.taking.mute.store(true, Ordering::SeqCst);
        // A frame whose reply is lost: the clock's, within a second or so.
        drawn(&view);
        let pressed = Instant::now();
        for (key, address) in [(b'5', "@health"), (b'4', "@inbox")] {
            view.key(key);
            until("the screen didn't change", || {
                screen(&view.out(), PANE).contains(address)
            });
        }
        fastest = fastest.min(pressed.elapsed());
        if fastest < LIMIT {
            break;
        }
        // The pane answers again, a frame at least, before the next try.
        view.taking.mute.store(false, Ordering::SeqCst);
        drawn(&view);
    }
    assert!(fastest < LIMIT, "two switches took {fastest:?} at best");
    view.key(b'q');
    let status = view.ended(Duration::from_secs(30), "q");
    assert!(status.success(), "{status:?}");
}

/// A pane that takes a while to parse each frame is never more than a few behind, however
/// fast the keys come, so it shows the last one's screen soon after it.
#[test]
fn a_pane_slow_to_parse_isnt_sent_ever_more_frames() {
    let server = Server::busy();
    let mut view = View::start(&server, PANE).read();
    view.shows("● live", Duration::from_secs(30));
    view.taking.parse.store(150, Ordering::SeqCst);
    view.taking.most_unparsed.store(0, Ordering::SeqCst);
    let began = Instant::now();
    while began.elapsed() < Duration::from_secs(4) {
        for key in *b"54" {
            view.key(key);
            thread::sleep(Duration::from_millis(30));
        }
    }
    let most = view.taking.most_unparsed.load(Ordering::SeqCst);
    assert!((1..=3).contains(&most), "{most} frames behind");
    view.key(b'q');
    let status = view.ended(Duration::from_secs(30), "q");
    assert!(status.success(), "{status:?}");
}

/// A style that couldn't be kept is said on screen once the save has failed: `c` doesn't wait
/// for the disk, so the loop says it later.
#[test]
fn a_style_that_couldnt_be_kept_is_said_on_the_screen() {
    let server = Server::busy();
    let mut view = View::start(&server, PANE).read();
    view.shows("● live", Duration::from_secs(30));
    // Where `ui.toml` goes there is a directory, which can't be read as a file or written over.
    std::fs::create_dir(view.dir.path().join("muster").join("ui.toml")).expect("made");
    // The Agents tab, the first agent opened, its task, and the whole of it; then `c`.
    for (keys, address) in [("3", "@agents"), ("j\r", "@agent/"), ("ob", "@task/")] {
        for key in keys.bytes() {
            view.key(key);
        }
        view.shows(address, Duration::from_secs(30));
    }
    view.key(b'c');
    view.shows("colour: quiet (not kept: ", Duration::from_secs(20));
}

/// The read positions are on the disk before the process ends, though the disk is slow: a
/// signal that comes while they are being written lets the pane go back, and then waits. The
/// hold that makes the disk slow is in builds with debug assertions only.
#[cfg(debug_assertions)]
#[test]
fn a_signal_waits_for_the_read_positions_being_written() {
    let server = Server::busy();
    let hold = tempfile::tempdir().expect("a temporary directory");
    let go = hold.path().join("go");
    let mut view = View::start_env(
        &server,
        pty(PANE),
        &["--images", "off"],
        &[("MUSTER_UI_HOLD_SAVES_UNTIL", &go)],
    )
    .read();
    view.shows("● live", Duration::from_secs(30));
    // The Agents tab, the first agent selected and opened: it is read as of now.
    view.key(b'3');
    view.shows("@agents", Duration::from_secs(30));
    view.key(b'j');
    view.key(b'\r');
    view.shows("@agent/", Duration::from_secs(30));
    let kept = view.dir.path().join(".local/state/muster/ui-read.toml");
    view.signal(Signal::TERM);
    until("the pane wasn't given back", || {
        view.line_discipline_restored() && view.written(LEFT)
    });
    thread::sleep(Duration::from_millis(500));
    assert!(
        view.child.try_wait().expect("waited").is_none(),
        "it didn't wait"
    );
    assert!(!kept.exists(), "written while held");
    std::fs::write(&go, "").expect("released");
    let status = view.ended(Duration::from_secs(30), "released");
    assert_eq!(status.signal(), Some(Signal::TERM.as_raw()), "{status:?}");
    let text = std::fs::read_to_string(&kept).expect("the positions were kept");
    assert!(text.contains("[read]"), "{text}");
}

/// A signal that arrives while the view still asks the pane what it can do is not lost.
#[test]
fn a_signal_during_start_up_ends_it() {
    let server = Server::start();
    let mut view = View::start(&server, PANE).read();
    view.probed();
    view.signal(Signal::TERM);
    let status = view.ended(Duration::from_secs(30), "SIGTERM during start-up");
    assert_eq!(status.signal(), Some(Signal::TERM.as_raw()), "{status:?}");
    view.gave_the_pane_back();
}

/// A pane that floods the view with reports, as fast as it takes them, holds up neither
/// SIGTERM nor `q`: neither waits behind the reports queued before it.
#[test]
fn a_flood_of_reports_holds_up_neither_sigterm_nor_q() {
    let server = Server::start();
    for by_key in [false, true] {
        let mut view = View::start(&server, PANE).read();
        view.shows("● live", Duration::from_secs(30));
        let stop = Arc::new(AtomicBool::new(false));
        let flood =
            {
                let stop = Arc::clone(&stop);
                let mut to = view.master.try_clone().expect("cloned");
                // Mouse motion, whole reports in each write.
                let reports = b"\x1b[<35;120;48M".repeat(300);
                thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) && to.write_all(&reports).is_ok() {}
                })
            };
        thread::sleep(Duration::from_secs(4));
        if by_key {
            stop.store(true, Ordering::SeqCst);
            flood.join().expect("the flood ends");
            view.key(b'q');
            let status = view.ended(Duration::from_secs(3), "q after a flood");
            assert!(status.success(), "{status:?}");
        } else {
            view.signal(Signal::TERM);
            let status = view.ended(Duration::from_secs(3), "SIGTERM in a flood");
            stop.store(true, Ordering::SeqCst);
            assert_eq!(status.signal(), Some(Signal::TERM.as_raw()), "{status:?}");
        }
        view.gave_the_pane_back();
    }
}

/// A pane that has stopped reading holds the view up in the middle of a frame. SIGTERM
/// and `q` still end it, `q` even behind more reports than the view's queue holds. The
/// temporary images are removed, and the pane, once it reads again, is reset.
#[test]
fn a_pane_that_stops_reading_keeps_neither_sigterm_nor_q_from_ending_it() {
    let server = Server::busy();
    for case in ["SIGTERM", "q", "q behind a full queue"] {
        let mut view = View::start_with(&server, pty((600, 300)), &["--medium", "file"])
            .offers_images()
            .read();
        view.stall_in_a_whole_frame();
        assert!(!view.line_discipline_restored(), "it has the pane");
        match case {
            "SIGTERM" => view.signal(Signal::TERM),
            "q" => view.key(b'q'),
            _ => {
                let mut to = view.master.try_clone().expect("cloned");
                thread::spawn(move || {
                    let _ = to.write_all(&b"\x1b[<35;120;48M".repeat(1500));
                    let _ = to.write_all(b"q");
                });
            }
        }
        // By design at most 5 s: 1 s for a `q` behind a full queue to be read, 3 s before
        // the process ends without a view that is busy rather than held in its write, and
        // 1 s for the reset then. Twice that, for a busy machine.
        let status = view.ended(Duration::from_secs(10), case);
        if case == "SIGTERM" {
            assert_eq!(status.signal(), Some(Signal::TERM.as_raw()), "{status:?}");
        } else {
            assert!(status.success(), "{case}: {status:?}");
        }
        assert_eq!(view.images_left(), 0, "{case}");
        view.taking.stalled.store(false, Ordering::SeqCst);
        view.gave_the_pane_back();
    }
}

/// A slow pane, a thin link say, is still taking a large frame when `q` or SIGTERM comes.
/// The view waits for it and gives the pane back, rather than leaving it half written.
///
/// The pane here is a thread of this test, and on a busy machine it may itself be so slow
/// that the view sees it take nothing for a second and rightly gives it up, which its trace
/// says: such a run shows nothing, and is done again.
#[test]
fn a_slow_pane_is_waited_for_and_given_back() {
    const RUNS: usize = 8;
    for by_key in [false, true] {
        let whole = (0..RUNS).any(|_| a_slow_pane_takes_its_frame(by_key));
        assert!(whole, "by key {by_key}: given up on in each of {RUNS} runs");
    }
}

/// One run of [`a_slow_pane_is_waited_for_and_given_back`]; false when the pane was so slow
/// that the view gave it up.
fn a_slow_pane_takes_its_frame(by_key: bool) -> bool {
    let server = Server::busy();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let trace = dir.path().join("trace");
    let mut view = View::start_env(
        &server,
        pty((400, 100)),
        &["--medium", "inline"],
        &[("MUSTER_UI_TRACE", &trace)],
    )
    .offers_images()
    .read();
    // The whole board first, not a frame drawn before the server answered: it is as large as
    // the one asked for next, and the rest of it would pass for that one's start.
    until("no image was drawn", || {
        let out = view.out();
        find(&out, INLINE_IMAGE).is_some_and(|at| contains(&out[at..], FRAME_END))
    });
    // From here the pane takes 25 kB a second, and a resize asks for a whole frame.
    view.taking.rate.store(25_000, Ordering::SeqCst);
    view.taking.slowest.store(0, Ordering::SeqCst);
    let mark = view.out().len();
    view.resize((401, 100));
    // Into that frame, past what a frame of changes holds, with most of it to come:
    // more than the 3 s after which a view that took nothing would be ended.
    let mut asked = mark;
    until("no whole frame was started", || {
        let out = view.out();
        asked = out.len();
        let since = &out[mark..];
        let last = since
            .windows(FRAME_START.len())
            .rposition(|w| w == FRAME_START);
        last.is_some_and(|at| since.len() > at + 8192 && !contains(&since[at..], FRAME_END))
    });
    if by_key {
        view.key(b'q');
    } else {
        view.signal(Signal::TERM);
    }
    static PAUSED: AtomicBool = AtomicBool::new(false);
    if !PAUSED.swap(true, Ordering::SeqCst) {
        view.taking.pause_once.store(true, Ordering::SeqCst);
    }
    let status = view.ended(Duration::from_secs(60), "a slow pane");
    if by_key {
        assert!(status.success(), "{status:?}");
    } else {
        assert_eq!(status.signal(), Some(Signal::TERM.as_raw()), "{status:?}");
    }
    view.taking.rate.store(0, Ordering::SeqCst);
    view.gave_the_pane_back();
    let said = std::fs::read_to_string(&trace).expect("the trace");
    if said.contains("the pane takes nothing") {
        let slowest = view.taking.slowest.load(Ordering::SeqCst);
        assert!(
            slowest >= 900,
            "given up on, but the pane took {A_ROOMFUL} bytes in {slowest} ms at most:\n{said}"
        );
        eprintln!("this run's pane took {slowest} ms over {A_ROOMFUL} bytes: another");
        return false;
    }
    // The frame on its way arrived whole, rather than cut short for the reset.
    assert!(
        contains(&view.out()[asked..], FRAME_END),
        "the frame was cut:\n{said}"
    );
    true
}

/// Where the view can't open its terminal again (another user's, say), a stalled pane
/// holds its writes where it can't see them: the process then ends without it, with the
/// line discipline given back and the temporary images removed.
#[test]
fn a_view_held_in_a_write_is_ended_without_it() {
    let server = Server::busy();
    let (master, slave) = pty((600, 300));
    let name = rustix::termios::ttyname(&slave, Vec::new()).expect("a name");
    std::fs::set_permissions(
        name.to_str().expect("UTF-8"),
        std::fs::Permissions::from_mode(0o000),
    )
    .expect("set");
    let mut view = View::start_with(&server, (master, slave), &["--medium", "file"])
        .offers_images()
        .read();
    view.stall_in_a_whole_frame();
    view.signal(Signal::TERM);
    let status = view.ended(Duration::from_secs(10), "held in a write");
    assert_eq!(status.signal(), Some(Signal::TERM.as_raw()), "{status:?}");
    assert!(view.line_discipline_restored(), "the pane is still raw");
    assert_eq!(view.images_left(), 0);
}

/// A pane that has stopped reading holds the view's loop in a write for as long as it
/// does, while the polls go on. What they read must not pile up for the loop, and nothing
/// may spin. When the pane reads again, what the server says by then is drawn.
#[cfg(target_os = "linux")]
#[test]
fn a_stalled_pane_keeps_neither_the_polls_it_missed_nor_a_processor_busy() {
    const MIB: usize = 1024 * 1024;
    let server = Server::heavy(2 * MIB);
    let mut view = View::start(&server, PANE).read();
    view.shows("● live", Duration::from_secs(30));

    view.taking.stalled.store(true, Ordering::SeqCst);
    // A whole frame, far more than a pseudo-terminal holds unread.
    view.resize((600, 300));
    // Each poll is waited for on its own: at one a second, 20 take over 20 s, and far
    // longer on a busy machine.
    let polled = |more: usize| {
        let mut seen = server.polls.load(Ordering::SeqCst);
        let at = seen + more;
        while seen < at {
            until("the polls stopped", || {
                server.polls.load(Ordering::SeqCst) > seen
            });
            seen = server.polls.load(Ordering::SeqCst);
        }
    };
    // The loop is in its write by then, and the memory of a poll or two has settled.
    polled(6);
    let (memory, time, began) = (view.resident(), view.processor_time(), Instant::now());
    polled(20);
    let grown = view.resident().saturating_sub(memory);
    let (busy, window) = (view.processor_time().saturating_sub(time), began.elapsed());
    // Kept, those 20 polls would be 40 MiB of metrics alone.
    assert!(grown < 16 * MIB, "{} MiB more over 20 polls", grown / MIB);
    // A loop that spins takes a whole processor.
    assert!(
        busy < window / 3,
        "{busy:?} of processor time in {window:?}"
    );

    server.down.store(true, Ordering::SeqCst);
    thread::sleep(Duration::from_secs(3));
    view.resize(PANE);
    view.taking.stalled.store(false, Ordering::SeqCst);
    view.shows("can't vouch", Duration::from_secs(30));
    view.key(b'q');
    let status = view.ended(Duration::from_secs(10), "q after a stall");
    assert!(status.success(), "{status:?}");
    view.gave_the_pane_back();
}

/// Your inbox is read from the UI, by key and by click: the position moves on the server, as
/// you and not as a passive read, and the count follows at once, with no poll answered since.
#[test]
fn notices_are_marked_read_on_the_server_by_key_and_by_click() {
    let within = Duration::from_secs(30);
    let server = Server::with_inbox();
    server.inbox().holds_polls = true;
    let mut view = View::start(&server, PANE).read();
    view.shows("● live", within);
    view.key(b'4');
    view.shows("21 unread as 8 items", within);
    // The oldest alone.
    view.key(b'n');
    view.key(b'm');
    view.shows("20 unread as 7 items · read to #1871", within);
    // Up to one of them, on its own mark: the group's row ends with it.
    view.click_after("#1892", "✓");
    view.shows("as 4 items · read to #1969", within);
    // All of the rest, once that is confirmed.
    view.click("✓ all read");
    view.shows("notices read?", within);
    assert_eq!(server.inbox().read, 1969);
    view.click_after(" read?", " no");
    view.shows("next unread", within);
    view.click("✓ all read");
    view.shows("notices read?", within);
    view.click_after(" read?", " yes");
    view.shows("nothing unread", within);
    server.inbox().holds_polls = false;
    assert_eq!(server.inbox().read, 2011);
    // The next polls agree with it.
    let polled = server.inbox().seen.len();
    until("no poll read the inbox", || {
        server.inbox().seen.len() > polled + 2
    });
    view.shows("nothing unread", within);

    let inbox = server.inbox();
    let (posts, gets): (Vec<_>, Vec<_>) = inbox
        .seen
        .iter()
        .partition(|(first, ..)| first.starts_with("POST"));
    let through: Vec<Value> = posts
        .iter()
        .map(|(.., body)| serde_json::from_str(body).expect("JSON"))
        .collect();
    let numbers = [1871, 1969, 2011].map(|n| json!({ "through": n }));
    assert_eq!(through, numbers);
    for (first, headers, _) in &posts {
        assert!(first.starts_with("POST /v1/inbox/read "), "{first}");
        assert!(headers.contains("muster-agent: mac:human\r\n"), "{headers}");
        assert!(headers.contains("idempotency-key: "), "{headers}");
        assert!(!headers.contains("passive"), "{headers}");
    }
    for (_, headers, _) in &gets {
        assert!(headers.contains("muster-agent-passive: true"), "{headers}");
    }
}

/// A position the server doesn't move is said, and the inbox stays as it was.
#[test]
fn a_mark_the_server_refuses_is_said_and_changes_nothing() {
    let within = Duration::from_secs(30);
    let server = Server::with_inbox();
    server.inbox().refuses = true;
    let mut view = View::start(&server, PANE).read();
    view.shows("● live", within);
    view.key(b'4');
    view.shows("21 unread as 8 items", within);
    view.click("✓ all read");
    view.shows("Mark 21 notices read?", within);
    view.key(b'\r');
    view.shows("nothing marked read: not here", within);
    view.shows("21 unread as 8 items · read to #1870", within);
    assert_eq!(server.inbox().read, 1870);
}

/// The whole way round by the mouse alone: the tabs, a notice's task and check and back from
/// each, the text form and back, and out.
#[test]
fn the_mouse_alone_goes_everywhere_and_quits() {
    let within = Duration::from_secs(30);
    let server = Server::with_inbox();
    let mut view = View::start(&server, PANE).read();
    view.shows("● live", within);
    for (tab, address) in [
        ("2 Graph", "@graph"),
        // Without images the graph is its text form, whose key row has the other views.
        (" 3 ", "@agents"),
        ("5 Health", "@health"),
        ("6 Debrief", "@debrief"),
        ("4 Inbox", "@inbox"),
    ] {
        view.click(tab);
        view.shows(address, within);
    }
    view.shows("21 unread as 8 items", within);
    view.click("#2004");
    view.shows("@mus-61", within);
    view.click("esc");
    view.shows("@inbox", within);
    view.click("#2011");
    view.shows("› ", within);
    view.shows("@health", within);
    view.click("esc");
    view.shows("@inbox", within);
    view.click("t  text");
    view.shows("muster 4 Inbox", within);
    view.click("1  overview");
    view.shows("@overview", within);
    view.click(" q ");
    let status = view.ended(Duration::from_secs(30), "a click on q");
    assert!(status.success(), "{status:?}");
    view.gave_the_pane_back();
}
