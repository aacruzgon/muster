//! What is read of the procedures for the by-step view with no live run, against a stub
//! server: one request a project, what a failure leaves on the screen, and which of
//! `muster-ui`'s commands ask for them.
use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use jiff::tz::TimeZone;
use muster::client::{Client, Policy};
use muster::config::{Environment, Settings};
use muster_core::ProjectKey;
use muster_ui::canvas::{Canvas, Pixels};
use muster_ui::frontier::{self, GraphRead};
use muster_ui::model::Model;
use muster_ui::runs;
use muster_ui::screens::Screen;
use muster_ui::screens::graph::{LaidOut, Options, draw_with};
use muster_ui::snapshot::{Answer, Snapshot};
use muster_ui::theme::{Mode, Theme};
use serde_json::{Value, json};

#[expect(dead_code, reason = "others use the rest")]
mod common;
use common::fixture;

/// What `musterd` says of a read that ran out of the store's time.
const NO_TIME: &str = "database unavailable";

#[derive(Default)]
struct State {
    seen: Vec<String>,
    /// Status by path; 0 hangs.
    bad: BTreeMap<String, (u16, &'static str)>,
}

struct Stub {
    dir: tempfile::TempDir,
    state: Arc<Mutex<State>>,
}

fn serve(mut stream: TcpStream, state: &Mutex<State>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let mut h = String::new();
    while reader.read_line(&mut h)? > 0 && !h.trim_end().is_empty() {
        h.clear();
    }
    let target = first.split_whitespace().nth(1).unwrap_or_default();
    let path = target.split('?').next().unwrap().to_owned();
    let bad = {
        let mut s = state.lock().unwrap();
        s.seen.push(path.clone());
        s.bad.get(&path).copied()
    };
    let whole = || serde_json::to_value(fixture("graph")).unwrap();
    let listed = match path.as_str() {
        "/v1/status" => Some(whole()["status"].clone()),
        "/v1/projects" => Some(json!({ "projects": whole()["projects"] })),
        "/v1/tasks" | "/v1/ready" => Some(json!({ "tasks": [] })),
        "/v1/doctor" => Some(whole()["doctor"].clone()),
        _ => None,
    };
    let mut words = path.trim_start_matches("/v1/projects/").split('/');
    let (project, what) = (words.next().unwrap(), words.next().unwrap_or_default());
    let (status, body) = match bad {
        Some((0, _)) => {
            thread::sleep(Duration::from_secs(20));
            return Ok(());
        }
        Some((code, said)) => {
            // The store's own deadline is `unreachable`, which isn't sent again.
            let exit = match (code, said) {
                (503, NO_TIME) => muster_core::ExitCode::Unreachable,
                (503, _) => muster_core::ExitCode::Busy,
                _ => muster_core::ExitCode::NotFound,
            };
            let p = muster_api::Problem::new(exit, said).unwrap();
            (code, serde_json::to_string(&p).unwrap())
        }
        None if listed.is_some() => (200, listed.unwrap_or_default().to_string()),
        None if what == "graph" => (
            200,
            json!({"project": project, "tasks": [], "links": []}).to_string(),
        ),
        None => {
            let world: Value =
                serde_json::from_str(include_str!("fixtures/procedures.json")).unwrap();
            let mut p = world["procedures"][0].clone();
            p["project"] = json!(project);
            (200, json!({"procedures": [p]}).to_string())
        }
    };
    let kind = if status == 200 {
        "json"
    } else {
        "problem+json"
    };
    write!(
        stream,
        "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Type: application/{kind}\r\n\
         Content-Length: {}\r\nMuster-API-Version: 1\r\nMuster-Min-CLI-Version: 0.1.0\r\n\r\n{body}",
        body.len()
    )
}

impl Stub {
    fn new() -> Self {
        let state = Arc::<Mutex<State>>::default();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let shared = Arc::clone(&state);
        thread::spawn(move || {
            for s in listener.incoming().flatten() {
                let shared = Arc::clone(&shared);
                thread::spawn(move || serve(s, &shared));
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("muster");
        std::fs::create_dir(&conf).unwrap();
        std::fs::write(
            conf.join("config.toml"),
            format!("server = \"{url}\"\nmachine = \"mac\"\n"),
        )
        .unwrap();
        let token = conf.join("token");
        std::fs::write(&token, "stub-token\n").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        Self { dir, state }
    }
    fn client(&self) -> Client {
        self.client_with(Policy::default())
    }
    /// A client whose limits only end a hang, so that a stalled runner isn't a server that
    /// gives no answer.
    fn patient(&self) -> Client {
        self.client_with(Policy {
            attempt: Duration::from_secs(50),
            connect: Duration::from_secs(20),
            deadline: Duration::from_secs(50),
            unreachable: Duration::from_secs(50),
            ..Policy::default()
        })
    }
    fn client_with(&self, policy: Policy) -> Client {
        let s = Settings::load(&Environment {
            xdg_config_home: Some(self.dir.path().to_owned()),
            ..Environment::default()
        })
        .unwrap();
        let agent = "mac:muster-ui".parse().unwrap();
        Client::with_policy(s.server, s.token, agent, None, policy)
    }
    fn bad(&self, path: &str, code: u16, said: &'static str) {
        self.state
            .lock()
            .unwrap()
            .bad
            .insert(path.into(), (code, said));
    }
    fn asked(&self) -> Vec<String> {
        let mut seen = std::mem::take(&mut self.state.lock().unwrap().seen);
        seen.retain(|p| p.ends_with("/procedures"));
        seen
    }
}

fn keys(s: &Snapshot) -> Vec<ProjectKey> {
    runs::without_runs(s)
}

fn read(
    stub: &Stub,
    s: &Snapshot,
    before: Option<&GraphRead>,
    of: &[ProjectKey],
) -> Answer<GraphRead> {
    let turns = &mut frontier::Turns::once();
    frontier::read(&stub.client(), s, frontier::HOPS, before, of, turns)
}

fn defined(a: &Answer<GraphRead>) -> Option<Vec<String>> {
    let Answer::Answered(r) = a else { return None };
    r.defined
        .as_ref()
        .map(|d| d.iter().map(|p| p.project.to_string()).collect())
}

fn text(snapshot: &Snapshot, cols: u16) -> String {
    let mut canvas = Canvas::new(cols, 30, Theme::new(Mode::Dark), Pixels::Drawn);
    let options = Options {
        laid_out: LaidOut::Steps,
        ..Options::default()
    };
    let model = Model::new(snapshot, snapshot.taken_at, TimeZone::UTC);
    draw_with(&model, &mut canvas, Screen::Graph, &options);
    let frame = canvas.finish();
    let line = |row| {
        let cells = (0..cols).map(|col| frame.cells[(col, row)].symbol());
        cells.collect::<String>().trim_end().to_owned()
    };
    (0..30).map(line).collect::<Vec<_>>().join("\n")
}

/// Each project is asked once, and none when the view asks of none; what was read stays.
#[test]
fn one_request_a_project_and_none_when_not_asked() {
    let (stub, mut s) = (Stub::new(), fixture("graph"));
    let first = read(&stub, &s, None, &[]);
    assert_eq!((defined(&first), stub.asked()), (None, vec![]));
    let of = keys(&s);
    let all = read(&stub, &s, None, &of);
    let want: Vec<String> = of
        .iter()
        .map(|k| format!("/v1/projects/{k}/procedures"))
        .collect();
    assert_eq!(stub.asked(), want);
    assert_eq!(defined(&all).unwrap().len(), of.len());
    // A run appears: nothing is asked, and what was read stays for when it ends.
    let Answer::Answered(kept) = &all else {
        panic!()
    };
    let during = read(&stub, &s, Some(kept), &[]);
    assert_eq!((defined(&during), stub.asked()), (defined(&all), vec![]));
    s.graph = Some(during);
    assert!(text(&s, 171).contains("--procedure pr"));
    assert_eq!(keys(&fixture("procedures")), []);
}

/// A project whose procedures the server refuses hides no other's, and the view says why.
#[test]
fn a_refused_project_hides_no_others() {
    for (code, said) in [
        (403, "forbidden here"),
        (404, "no such thing"),
        (503, "busy now"),
    ] {
        let (stub, mut s) = (Stub::new(), fixture("graph"));
        let of = keys(&s);
        stub.bad(&format!("/v1/projects/{}/procedures", of[0]), code, said);
        let got = read(&stub, &s, None, &of);
        assert_eq!(defined(&got).unwrap().len(), of.len() - 1, "{code}");
        s.graph = Some(got);
        for cols in [54, 171] {
            let t = text(&s, cols);
            let line = format!("{}: procedures not read: {said}", of[0]);
            assert!(t.contains(&line) && t.contains("--procedure pr"), "{t}");
            assert_eq!(t.matches("not read").count(), 1, "{t}");
            assert!(!t.contains("no procedure is defined"), "{t}");
        }
    }
}

/// With no answer, or none that is any use, nothing is claimed of the procedures.
#[test]
fn procedures_that_are_not_read_are_said_not_to_be() {
    for (code, said) in [(404, "no such route"), (0, "")] {
        let (stub, mut s) = (Stub::new(), fixture("graph"));
        let of = keys(&s);
        for k in &of {
            stub.bad(&format!("/v1/projects/{k}/procedures"), code, said);
        }
        let got = read(&stub, &s, None, &of);
        assert_eq!(defined(&got), None);
        if code == 0 {
            let mut asked = stub.asked();
            asked.dedup();
            assert_eq!(
                asked.len(),
                1,
                "a server that is silent is asked of one project"
            );
        }
        s.graph = Some(got);
        let t = text(&s, 171);
        // A server that answers is asked of each project, and each is named.
        let lines = if code == 0 { 1 } else { of.len() };
        assert_eq!(t.matches("procedures not read").count(), lines, "{t}");
    }
}

/// A project that fails later keeps what was read of it.
#[test]
fn a_failure_after_a_read_keeps_it() {
    let (stub, s) = (Stub::new(), fixture("graph"));
    let of = keys(&s);
    let all = read(&stub, &s, None, &of);
    let Answer::Answered(kept) = &all else {
        panic!()
    };
    stub.bad(&format!("/v1/projects/{}/procedures", of[1]), 403, "no");
    let mut again = defined(&read(&stub, &s, Some(kept), &of)).unwrap();
    again.sort();
    let mut before = defined(&all).unwrap();
    before.sort();
    assert_eq!(again, before);
}

/// The procedures are asked for after the graph, so its failure is theirs.
#[test]
fn a_graph_that_is_not_read_is_said() {
    let (stub, mut s) = (Stub::new(), fixture("graph"));
    let of = keys(&s);
    for k in &of {
        stub.bad(&format!("/v1/projects/{k}/graph"), 403, "graph forbidden");
    }
    s.graph = Some(read(&stub, &s, None, &of));
    assert!(text(&s, 171).contains("graph forbidden"));
}

/// A project each, with open work, whose graph reads run out of the store's time on `stub`.
const TIMING_OUT: [&str; 5] = ["api", "app", "cli", "doc", "web"];

fn timing_out(stub: &Stub) -> Snapshot {
    let mut s = fixture("graph");
    let open = |t: &&muster_api::TaskView| t.status.known() != Some(&muster_core::Status::Closed);
    let task = s.tasks.iter().find(open).expect("an open task").clone();
    s.tasks = TIMING_OUT
        .iter()
        .map(|project| {
            let mut task = task.clone();
            task.id = format!("{project}-1").parse().unwrap();
            stub.bad(&graph_path(project), 503, NO_TIME);
            task
        })
        .collect();
    s
}

fn graph_path(project: &str) -> String {
    format!("/v1/projects/{project}/graph")
}

/// The graph reads the stub has had, a request sent again counted once.
fn graphs(state: &Mutex<State>) -> Vec<String> {
    let mut seen = state.lock().unwrap().seen.clone();
    seen.retain(|p| p.ends_with("/graph"));
    seen.dedup();
    seen
}

/// `render` and `snapshot` have no next pass, so their read asks every project, however long
/// the reads that fail take.
#[test]
fn a_single_read_asks_every_project_however_long_failures_take() {
    let stub = Stub::new();
    let s = timing_out(&stub);
    // Each look at the clock is 3 s on: a budget would end the pass after two reads.
    let mut at = Instant::now();
    let clock = move || {
        at += Duration::from_secs(3);
        at
    };
    let got = frontier::read_all(&stub.patient(), &s, frontier::HOPS, &[], clock);
    assert_eq!(graphs(&stub.state), TIMING_OUT.map(graph_path));
    assert_eq!(got, Answer::Failed(NO_TIME.to_owned()));
}

/// Against a server whose graph reads all run out of the store's time, a pass starts no read
/// once they have taken 6 s, and those after it reach the projects it left.
#[test]
fn graph_reads_that_time_out_are_budgeted_and_go_round() {
    let stub = Stub::new();
    let mut s = timing_out(&stub);
    // A clock on which each request the server has had took 2 s.
    let (state, start) = (Arc::clone(&stub.state), Instant::now());
    let mut turns = frontier::Turns::new(move || {
        let had = u32::try_from(graphs(&state).len()).unwrap();
        start + Duration::from_secs(2) * had
    });
    let client = stub.patient();
    let mut asked = 0;
    for want in [["api", "app", "cli"], ["doc", "web", "api"]] {
        let got = frontier::read(&client, &s, frontier::HOPS, None, &[], &mut turns);
        let seen = graphs(&stub.state);
        assert_eq!(seen[asked..], want.map(graph_path));
        asked = seen.len();
        assert_eq!(got, Answer::Failed(NO_TIME.to_owned()));
        s.graph = Some(got);
        assert!(text(&s, 171).contains("procedures not read: database unavailable"));
    }
}

/// So is its failure over a graph read before, when the procedures never were.
#[test]
fn a_graph_read_that_fails_later_is_said_while_no_procedure_is_read() {
    let mut s = fixture("graph");
    let Some(Answer::Answered(read)) = &mut s.graph else {
        panic!("the fixture has its graph");
    };
    read.failure = Some("graph busy".to_owned());
    let t = text(&s, 171);
    assert!(t.contains("procedures not read: graph busy"), "{t}");
}

/// `muster-ui render` has no by-step form, so it asks for no procedure; a snapshot file holds
/// them for the view of it.
#[test]
fn render_asks_for_no_procedure_and_snapshot_for_each_projects() {
    let stub = Stub::new();
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_muster-ui"))
            .env_clear()
            .env("XDG_CONFIG_HOME", stub.dir.path())
            .args(args)
            .output()
            .expect("muster-ui runs");
        assert!(out.status.success(), "{out:?}");
    };
    let png = stub.dir.path().join("graph.png");
    let png = png.to_str().expect("a path");
    run(&["render", "graph", "--size", "700x560", "--out", png]);
    assert_eq!(stub.asked(), Vec::<String>::new());
    run(&["snapshot", "--out", "-"]);
    assert_eq!(stub.asked().len(), fixture("graph").projects.len());
}
