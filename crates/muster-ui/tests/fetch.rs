//! What the binary reads from a server, against a stub that answers as `musterd` does.

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use muster::client::Client;
use muster::config::{Environment, Settings};
use muster_ui::focus::{self, Focus};
use muster_ui::snapshot::{Answer, History, Snapshot};
use serde_json::{Value, json};

/// Every page of a task's notes is in the snapshot (GitHub #443): the UI reads a task through
/// the CLI's `task_detail`, which follows `notes_next`.
#[test]
fn a_snapshot_holds_every_page_of_a_tasks_notes() {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/needs-you.json")).unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = answer(stream, &fixture);
        }
    });
    let dir = tempfile::tempdir().expect("a temporary directory");
    let conf = dir.path().join("muster");
    std::fs::create_dir(&conf).expect("made");
    let config = format!("server = \"{server}\"\nmachine = \"mac\"\n");
    std::fs::write(conf.join("config.toml"), config).expect("written");
    let token = conf.join("token");
    std::fs::write(&token, "stub-token\n").expect("written");
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).expect("set");

    let run = Command::new(env!("CARGO_BIN_EXE_muster-ui"))
        .env_clear()
        .env("XDG_CONFIG_HOME", dir.path())
        .args(["snapshot", "--out", "-"])
        .output()
        .expect("muster-ui runs");
    assert!(run.status.success(), "{run:?}");
    let snapshot: Value = serde_json::from_slice(&run.stdout).expect("a snapshot");
    let bodies: Vec<&str> = snapshot["details"][0]["notes"]
        .as_array()
        .expect("the watched task's notes")
        .iter()
        .filter_map(|n| n["body"].as_str())
        .collect();
    assert_eq!(bodies, ["the first page", "the second page"]);
    // The stub has no graph of a project, as an older server, so that of the claimed task, on
    // the frontier, is read instead, to the UI's depth.
    assert!(snapshot["graph"]["answered"].get("projects").is_none());
    let root = &snapshot["graph"]["answered"]["roots"][0];
    assert_eq!(root["root"], snapshot["tasks"][0]["id"], "{snapshot}");
    assert_eq!(root["links"][0]["to"], "mus-999");
}

/// Answers one `GET` from `fixture`: its lists, and one task in progress whose notes are two
/// pages. What the UI can do without is "not found".
fn answer(mut stream: TcpStream, fixture: &Value) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    let mut header = String::new();
    while reader.read_line(&mut header)? > 0 && !header.trim_end().is_empty() {
        header.clear();
    }
    let target = request.split_whitespace().nth(1).unwrap_or_default();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let watched = fixture["details"]
        .as_array()
        .and_then(|all| {
            all.iter()
                .find(|d| d["task"]["status"] == "in_progress" && d["notes"][0].is_object())
        })
        .expect("a task in progress with a note");
    let body = match path.strip_prefix("/v1") {
        Some("/status") => Some(fixture["status"].clone()),
        Some("/projects") => Some(json!({ "projects": fixture["projects"] })),
        Some("/tasks") => Some(json!({ "tasks": [watched["task"]] })),
        Some("/ready") => Some(json!({ "tasks": [] })),
        Some("/doctor") => Some(fixture["doctor"].clone()),
        Some(task) if task.ends_with("/graph") && query == "depth=512" => {
            let root = &watched["task"]["id"];
            let link = json!({ "kind": "blocks", "from": root, "to": "mus-999" });
            Some(json!({ "root": root, "tasks": [], "links": [link] }))
        }
        Some(task) if task.starts_with("/tasks/") => {
            let second = query.contains("notes_after=next");
            let mut note = watched["notes"][0].clone();
            note["body"] = json!(if second {
                "the second page"
            } else {
                "the first page"
            });
            let mut detail = json!({ "task": watched["task"], "links": [], "notes": [note] });
            if !second {
                detail["notes_next"] = json!("next");
            }
            Some(detail)
        }
        _ => None,
    };
    let (status, content, body) = body.map_or_else(
        || {
            // The router's own words for a path it doesn't serve.
            let said = if path.starts_with("/v1/projects/") {
                "no such route"
            } else {
                "not here"
            };
            let problem =
                muster_api::Problem::new(muster_core::ExitCode::NotFound, said).expect("a problem");
            let text = serde_json::to_string(&problem).expect("JSON");
            ("404 Not Found", "application/problem+json", text)
        },
        |body| ("200 OK", "application/json", body.to_string()),
    );
    write!(
        stream,
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: {content}\r\n\
         Content-Length: {}\r\nMuster-API-Version: 1\r\nMuster-Min-CLI-Version: 0.1.0\r\n\r\n{body}",
        body.len()
    )
}

/// A server like [`answer`]'s, with two tasks in progress, that answers busy to the next
/// `times` requests whose first line contains `matching`, as `musterd` does to a read that
/// waited too long for a turn (GitHub #464).
struct BusyServer {
    dir: tempfile::TempDir,
    /// How many busy answers it has left to give.
    left: Arc<AtomicUsize>,
    /// How many it has given.
    answered: Arc<AtomicUsize>,
    /// Its tasks, to change between polls.
    tasks: Arc<Mutex<Vec<Value>>>,
}

impl BusyServer {
    fn start(matching: &'static str, times: usize) -> Self {
        let fixture: Value = serde_json::from_str(include_str!("fixtures/needs-you.json")).unwrap();
        let tasks = Arc::new(Mutex::new(two_tasks(&fixture)));
        let listed = Arc::clone(&tasks);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let left = Arc::new(AtomicUsize::new(times));
        let answered = Arc::new(AtomicUsize::new(0));
        let (shared, counted) = (Arc::clone(&left), Arc::clone(&answered));
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let tasks = listed.lock().expect("the tasks").clone();
                let fixture = fixture.clone();
                let (left, answered) = (Arc::clone(&shared), Arc::clone(&counted));
                thread::spawn(move || {
                    let _ = respond(stream, |first| {
                        let busy = first.contains(matching)
                            && left
                                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                                    n.checked_sub(1)
                                })
                                .is_ok();
                        if busy {
                            answered.fetch_add(1, Ordering::SeqCst);
                            return Err(muster_core::ExitCode::Busy);
                        }
                        body_of(first, &fixture, &tasks).ok_or(muster_core::ExitCode::NotFound)
                    });
                });
            }
        });
        let dir = tempfile::tempdir().expect("a temporary directory");
        configure(dir.path(), &server);
        Self {
            dir,
            left,
            answered,
            tasks,
        }
    }

    /// A client of it, as the live view has.
    fn client(&self) -> Client {
        let env = Environment {
            xdg_config_home: Some(self.dir.path().to_owned()),
            ..Environment::default()
        };
        let settings = Settings::load(&env).expect("the stub's settings");
        let agent = "mac:muster-ui".parse().expect("an agent");
        Client::new(settings.server, settings.token, agent, None)
    }

    /// What `muster-ui snapshot` reads from it.
    fn snapshot(&self) -> Value {
        let run = Command::new(env!("CARGO_BIN_EXE_muster-ui"))
            .env_clear()
            .env("XDG_CONFIG_HOME", self.dir.path())
            .args(["snapshot", "--out", "-"])
            .output()
            .expect("muster-ui runs");
        assert!(run.status.success(), "{run:?}");
        serde_json::from_slice(&run.stdout).expect("a snapshot")
    }
}

/// A later poll keeps the notes the one before read, for the task that is busy now and for
/// those after it, which aren't asked for.
#[test]
fn a_busy_task_keeps_what_the_last_poll_read_of_it() {
    let server = BusyServer::start("/tasks/uwb-1?notes", 0);
    let client = server.client();
    let now = jiff::Timestamp::now();
    let first = Snapshot::fetch(&client, now, &Snapshot::empty(now)).expect("a snapshot");
    assert_eq!(first.details.len(), 2);
    server.left.store(usize::MAX, Ordering::SeqCst);
    let second = Snapshot::fetch(&client, now, &first).expect("a snapshot");
    assert_eq!(second.details, first.details);
    assert_eq!(
        server.answered.load(Ordering::SeqCst),
        3,
        "uwb-2 isn't asked"
    );
}

/// What a busy poll keeps is the last one's read, beside each task as listed now, and says
/// when it was read, however many busy polls followed; a good poll forgets that.
#[test]
fn what_a_busy_poll_keeps_says_when_it_was_read() {
    let server = BusyServer::start("/tasks/uwb-", 0);
    let client = server.client();
    let now = jiff::Timestamp::now();
    let later = |s| now + jiff::SignedDuration::from_secs(s);
    let first = Snapshot::fetch(&client, now, &Snapshot::empty(now)).expect("a snapshot");
    let Answer::Answered(read) = History::answer(&client, &first, None) else {
        panic!("a history");
    };
    for task in server.tasks.lock().expect("the tasks").iter_mut() {
        task["title"] = json!("renamed since");
        task["rev"] = json!(task["rev"].as_u64().expect("a revision") + 1);
    }
    server.left.store(usize::MAX, Ordering::SeqCst);

    let second = Snapshot::fetch(&client, later(5), &first).expect("a snapshot");
    let third = Snapshot::fetch(&client, later(10), &second).expect("a snapshot");
    assert_eq!(third.details.len(), 2);
    for detail in &third.details {
        assert_eq!(detail.task.title.as_str(), "renamed since");
        assert_eq!(detail.notes, first.details[0].notes);
    }
    let ages: Vec<_> = third.busy_notes.values().copied().collect();
    assert_eq!(ages, [Some(now), Some(now)]);

    let Answer::Answered(kept) = History::answer(&client, &second, Some(&read)) else {
        panic!("a history");
    };
    let Answer::Answered(kept) = History::answer(&client, &third, Some(&kept)) else {
        panic!("a history");
    };
    assert_eq!(kept.not_read, 0, "what is held isn't counted as not read");
    let held: Vec<_> = kept.tasks.iter().map(|t| (t.rev, t.as_of)).collect();
    let before: Vec<_> = read.tasks.iter().map(|t| (t.rev, Some(now))).collect();
    assert_eq!(held, before);

    server.left.store(0, Ordering::SeqCst);
    let fourth = Snapshot::fetch(&client, later(15), &third).expect("a snapshot");
    assert!(fourth.busy_notes.is_empty());
    let Answer::Answered(fresh) = History::answer(&client, &fourth, Some(&kept)) else {
        panic!("a history");
    };
    assert!(fresh.tasks.iter().all(|t| t.as_of.is_none()), "{fresh:?}");
}

/// The CLI's configuration under `dir`, for `server`.
fn configure(dir: &Path, server: &str) {
    let conf = dir.join("muster");
    std::fs::create_dir(&conf).expect("made");
    let config = format!("server = \"{server}\"\nmachine = \"mac\"\n");
    std::fs::write(conf.join("config.toml"), config).expect("written");
    let token = conf.join("token");
    std::fs::write(&token, "stub-token\n").expect("written");
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).expect("set");
}

/// Two tasks in progress, `uwb-1` and `uwb-2`, both changed just now.
fn two_tasks(fixture: &Value) -> Vec<Value> {
    let watched = fixture["details"]
        .as_array()
        .and_then(|all| all.iter().find(|d| d["task"]["status"] == "in_progress"))
        .expect("a task in progress");
    // Changed at the same instant, so the debrief reads them in id order.
    let changed = json!(jiff::Timestamp::now().to_string());
    ["uwb-1", "uwb-2"]
        .map(|id| {
            let mut task = watched["task"].clone();
            task["id"] = json!(id);
            task["updated_at"] = changed.clone();
            task
        })
        .to_vec()
}

/// What the server answers to `first`, a request's first line, when it isn't busy.
fn body_of(first: &str, fixture: &Value, tasks: &[Value]) -> Option<Value> {
    let target = first.split_whitespace().nth(1).unwrap_or_default();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    match path.strip_prefix("/v1")? {
        "/status" => Some(fixture["status"].clone()),
        "/projects" => Some(json!({ "projects": fixture["projects"] })),
        "/tasks" => Some(json!({ "tasks": tasks })),
        "/ready" => Some(json!({ "tasks": [] })),
        "/doctor" => Some(fixture["doctor"].clone()),
        "/projects/mus/procedures/pr" => {
            let version: u32 = query.strip_prefix("version=")?.parse().ok()?;
            let world: Value =
                serde_json::from_str(include_str!("fixtures/procedures.json")).ok()?;
            let mut definition = world["procedures"][0].clone();
            definition["version"] = json!(version);
            Some(definition)
        }
        other => {
            let id = other.strip_prefix("/tasks/")?;
            let task = tasks.iter().find(|t| t["id"] == id)?;
            let mut detail = json!({ "task": task, "links": [] });
            if query.contains("notes=true") {
                detail["notes"] = fixture["details"]
                    .as_array()?
                    .iter()
                    .find_map(|d| d["notes"][0].is_object().then(|| json!([d["notes"][0]])))?;
            } else {
                detail["events"] = json!([]);
            }
            Some(detail)
        }
    }
}

/// Reads one request and writes `answer`'s to its first line: a body, or a problem.
fn respond(
    mut stream: TcpStream,
    answer: impl FnOnce(&str) -> Result<Value, muster_core::ExitCode>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    let mut header = String::new();
    while reader.read_line(&mut header)? > 0 && !header.trim_end().is_empty() {
        header.clear();
    }
    let (status, content, body) = match answer(&request) {
        Ok(body) => ("200 OK", "application/json", body.to_string()),
        Err(code) => {
            let problem = muster_api::Problem::new(code, "not now").expect("a problem");
            let text = serde_json::to_string(&problem).expect("JSON");
            let status = if code == muster_core::ExitCode::Busy {
                "503 Service Unavailable"
            } else {
                "404 Not Found"
            };
            (status, "application/problem+json", text)
        }
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: {content}\r\n\
         Content-Length: {}\r\nMuster-API-Version: 1\r\nMuster-Min-CLI-Version: 0.1.0\r\n\r\n{body}",
        body.len()
    )
}

/// The ids of `list`'s entries, under `key`.
fn ids<'a>(list: &'a Value, key: &str) -> Vec<&'a str> {
    list.as_array()
        .expect("a list")
        .iter()
        .filter_map(|d| d.pointer(key).and_then(Value::as_str))
        .collect()
}

/// A busy read is sent again, so the poll reads everything.
#[test]
fn a_read_answered_busy_once_is_sent_again() {
    let server = BusyServer::start("/tasks/uwb-2?notes", 1);
    let snapshot = server.snapshot();
    assert_eq!(server.answered.load(Ordering::SeqCst), 1);
    assert_eq!(ids(&snapshot["details"], "/task/id"), ["uwb-1", "uwb-2"]);
}

/// A task whose notes stay busy doesn't discard the rest of the poll (GitHub #495).
#[test]
fn a_task_that_stays_busy_keeps_the_polls_other_reads() {
    let server = BusyServer::start("/tasks/uwb-2?notes", usize::MAX);
    let snapshot = server.snapshot();
    assert!(server.answered.load(Ordering::SeqCst) > 1);
    assert_eq!(ids(&snapshot["tasks"], "/id"), ["uwb-1", "uwb-2"]);
    assert_eq!(ids(&snapshot["details"], "/task/id"), ["uwb-1"]);
}

/// The same for the events the debrief reads: the task that stays busy is counted as not
/// read, and the others are kept.
#[test]
fn a_history_read_that_stays_busy_keeps_the_events_already_read() {
    let server = BusyServer::start("/tasks/uwb-2?events", usize::MAX);
    let snapshot = server.snapshot();
    let history = &snapshot["history"]["answered"];
    assert_eq!(ids(&history["tasks"], "/task"), ["uwb-1"], "{snapshot}");
    assert_eq!(history["not_read"], 1);
}

/// A detail screen's read that fails keeps what the last one read of a task that has changed
/// since, with up to when that was the whole of it: the last read's time, however many fail
/// after it (GitHub #533). A task that hasn't changed is as of now.
#[test]
fn a_detail_read_that_fails_says_up_to_when_what_it_keeps_is() {
    let server = BusyServer::start("/tasks/uwb-1?", 0);
    let client = server.client();
    let focus = Focus::Agent("mac:w".parse().expect("an agent"));
    let id = |id: &str| -> muster_core::TaskId { id.parse().expect("an id") };
    let rev = |rev: i64| -> muster_core::Revision {
        serde_json::from_value(json!(rev)).expect("a revision")
    };
    let at = |s: i64| jiff::Timestamp::from_second(s).expect("a time");
    let now: Vec<_> = {
        let tasks = server.tasks.lock().expect("the tasks");
        let rev_of = |i: usize| rev(tasks[i]["rev"].as_i64().expect("a revision"));
        vec![(id("uwb-1"), rev_of(0)), (id("uwb-2"), rev_of(1))]
    };
    let first = focus::read(&client, &focus, &now, None, at(100));
    assert_eq!((first.details.len(), first.failure.is_none()), (2, true));
    assert!(first.as_of.is_empty());

    // The first one changes, and can't be read.
    server.left.store(usize::MAX, Ordering::SeqCst);
    let changed = vec![(id("uwb-1"), rev(9_999)), now[1].clone()];
    let second = focus::read(&client, &focus, &changed, Some(&first), at(200));
    assert_eq!(second.details, first.details, "both are kept");
    assert!(second.failure.is_some());
    let kept: Vec<_> = second
        .as_of
        .iter()
        .map(|(t, at)| (t.clone(), *at))
        .collect();
    assert_eq!(kept, [(id("uwb-1"), at(100))]);
    let third = focus::read(&client, &focus, &changed, Some(&second), at(300));
    assert_eq!(
        third.as_of, second.as_of,
        "no later than the read that was whole"
    );

    server.left.store(0, Ordering::SeqCst);
    let fourth = focus::read(&client, &focus, &changed, Some(&third), at(400));
    assert!(fourth.as_of.is_empty() && fourth.failure.is_none());
}

/// A run on each of `server`'s tasks, both following `mus`'s `pr` v3.
fn follow_a_procedure(server: &BusyServer) {
    let world: Value = serde_json::from_str(include_str!("fixtures/procedures.json")).unwrap();
    let mut tasks = world["tasks"].as_array().expect("tasks").iter();
    let run = &tasks.find(|t| t["id"] == "mus-91").expect("mus-91")["procedure"];
    for (task, id) in (server.tasks.lock().expect("the tasks").iter_mut()).zip(["mus-1", "mus-2"]) {
        task["id"] = json!(id);
        task["procedure"] = run.clone();
    }
}

/// The definition that runs pinned is read once, at the version they pinned, and kept: it never
/// changes.
#[test]
fn a_pinned_definition_is_read_once() {
    let server = BusyServer::start("/procedures/", 0);
    follow_a_procedure(&server);
    let client = server.client();
    let now = jiff::Timestamp::now();
    let first = Snapshot::fetch(&client, now, &Snapshot::empty(now)).expect("a snapshot");
    assert_eq!(first.procedures.len(), 1, "one for the two runs");
    let project = "mus".parse().expect("a project");
    assert!(first.definition(&project, "pr", 3).is_some());
    assert!(first.definition(&project, "pr", 2).is_none());
    server.left.store(usize::MAX, Ordering::SeqCst);
    let second = Snapshot::fetch(&client, now, &first).expect("a snapshot");
    assert_eq!(second.procedures, first.procedures);
    assert_eq!(server.answered.load(Ordering::SeqCst), 0, "not asked again");
}

/// `server`'s tasks, one for each of `runs`: the version of `pr` it follows, and whether its run
/// is live.
fn follow_versions(server: &BusyServer, runs: &[(u32, bool)]) {
    follow_a_procedure(server);
    let mut tasks = server.tasks.lock().expect("the tasks");
    let one = tasks[0].clone();
    *tasks = (1..)
        .zip(runs)
        .map(|(n, (version, live))| {
            let mut task = one.clone();
            task["id"] = json!(format!("mus-{n}"));
            task["procedure"]["version"] = json!(version);
            if !live {
                task["procedure"]["ended"] = json!("done");
            }
            task
        })
        .collect();
}

fn versions(s: &Snapshot) -> Vec<u32> {
    let mut read: Vec<u32> = s.procedures.iter().map(|p| p.version).collect();
    read.sort_unstable();
    read
}

/// With more definitions missing than one poll reads, those of live runs are read first, and the
/// next poll reads the rest.
#[test]
fn the_definitions_of_live_runs_are_read_first() {
    let server = BusyServer::start("/procedures/", 0);
    let ended = (1..=9).map(|version| (version, false));
    follow_versions(&server, &ended.chain([(12, true)]).collect::<Vec<_>>());
    let client = server.client();
    let now = jiff::Timestamp::now();
    let first = Snapshot::fetch(&client, now, &Snapshot::empty(now)).expect("a snapshot");
    assert_eq!(versions(&first), [1, 2, 3, 4, 5, 6, 7, 12]);
    let second = Snapshot::fetch(&client, now, &first).expect("a snapshot");
    assert_eq!(versions(&second), [1, 2, 3, 4, 5, 6, 7, 8, 9, 12]);
}

/// A server too busy for one definition isn't asked for the next in the same poll: each would
/// wait as long.
#[test]
fn a_busy_definition_ends_the_reads_of_the_others() {
    let server = BusyServer::start("version=1", usize::MAX);
    follow_versions(&server, &[(1, true), (2, true), (3, true)]);
    let client = server.client();
    let now = jiff::Timestamp::now();
    let first = Snapshot::fetch(&client, now, &Snapshot::empty(now)).expect("a snapshot");
    assert!(server.answered.load(Ordering::SeqCst) > 0);
    assert_eq!(versions(&first), Vec::<u32>::new());
    server.left.store(0, Ordering::SeqCst);
    let second = Snapshot::fetch(&client, now, &first).expect("a snapshot");
    assert_eq!(versions(&second), [1, 2, 3]);
}

/// One that can't be read costs the poll nothing else, and the next poll asks again.
#[test]
fn a_definition_that_stays_busy_keeps_the_polls_other_reads() {
    let server = BusyServer::start("/procedures/", usize::MAX);
    follow_a_procedure(&server);
    let client = server.client();
    let now = jiff::Timestamp::now();
    let first = Snapshot::fetch(&client, now, &Snapshot::empty(now)).expect("a snapshot");
    assert!(server.answered.load(Ordering::SeqCst) > 0);
    assert_eq!((first.tasks.len(), first.details.len()), (2, 2));
    assert!(first.procedures.is_empty() && first.failure.is_none());
    server.left.store(0, Ordering::SeqCst);
    let second = Snapshot::fetch(&client, now, &first).expect("a snapshot");
    assert_eq!(second.procedures.len(), 1);
}
