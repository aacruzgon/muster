//! What the binary reads from a server, against a stub that answers as `musterd` does.

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::process::Command;
use std::thread;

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
            let problem = muster_api::Problem::new(muster_core::ExitCode::NotFound, "not here")
                .expect("a problem");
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
