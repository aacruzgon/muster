//! See `main.rs`. What the CLI sends, against the document: every request the contract
//! cases make, recorded on its way to the server, has a body and a query the operation's
//! schemas accept. And the export's lines, made from what the server holds, are valid
//! `ExportLine`s.

use std::collections::BTreeSet;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use muster_api::{ExportLine, Method, OPERATIONS, Operation, ProjectList, TaskDetail};
use serde_json::{Value, json};

use super::cases::{CASES, Case, plan};
use super::rig::{MACHINE_TOKEN, Rig};
use super::validate::validate;

/// One request as it reached the server.
#[derive(Debug, Clone)]
struct Seen {
    method: String,
    target: String,
    body: Vec<u8>,
}

/// A proxy in front of a rig's server that keeps every request passing through it.
struct Recorder {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Recorder {
    /// Starts one in front of `server`, `http://127.0.0.1:PORT`.
    fn start(server: &str) -> Self {
        let upstream = server.strip_prefix("http://").unwrap().to_owned();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&seen);
        std::thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let server = TcpStream::connect(&upstream).unwrap();
                let (mut answers, mut back) =
                    (server.try_clone().unwrap(), client.try_clone().unwrap());
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut answers, &mut back);
                    let _ = back.shutdown(Shutdown::Write);
                });
                let kept = Arc::clone(&kept);
                std::thread::spawn(move || relay(client, server, &kept));
            }
        });
        Self { url, seen }
    }

    /// Every request so far, and none of them again.
    fn take(&self) -> Vec<Seen> {
        std::mem::take(&mut self.seen.lock().unwrap())
    }
}

/// Reads requests from `client` and passes each to `server`, keeping a copy.
fn relay(client: TcpStream, mut server: TcpStream, kept: &Mutex<Vec<Seen>>) {
    let mut reader = BufReader::new(client);
    loop {
        let mut head = String::new();
        let mut length = 0;
        let mut chunked = false;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                let _ = server.shutdown(Shutdown::Write);
                return;
            }
            if let Some((k, v)) = line.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    length = v.trim().parse().unwrap();
                }
                chunked |= k.eq_ignore_ascii_case("transfer-encoding")
                    && v.trim().eq_ignore_ascii_case("chunked");
            }
            head.push_str(&line);
            if line == "\r\n" {
                break;
            }
        }
        // The bytes as they came, passed on unchanged, and the body they carry.
        let mut raw = Vec::new();
        let mut body = Vec::new();
        if chunked {
            loop {
                let mut size = String::new();
                reader.read_line(&mut size).unwrap();
                raw.extend_from_slice(size.as_bytes());
                let n = usize::from_str_radix(size.trim().split(';').next().unwrap(), 16).unwrap();
                let mut data = vec![0; n + 2];
                reader.read_exact(&mut data).unwrap();
                raw.extend_from_slice(&data);
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&data[..n]);
            }
        } else {
            body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            raw.clone_from(&body);
        }
        if head
            .lines()
            .any(|line| line.eq_ignore_ascii_case("content-encoding: zstd"))
        {
            body = zstd::stream::decode_all(body.as_slice()).unwrap();
        }
        let mut first = head.split_whitespace();
        let (method, target) = (first.next().unwrap(), first.next().unwrap());
        kept.lock().unwrap().push(Seen {
            method: method.to_owned(),
            target: target.to_owned(),
            body,
        });
        if server
            .write_all(head.as_bytes())
            .and_then(|()| server.write_all(&raw))
            .is_err()
        {
            return;
        }
    }
}

/// The document every check reads: `muster-api`'s, which `openapi.yaml` is written from.
fn document() -> Value {
    serde_json::to_value(muster_api::openapi()).unwrap()
}

const fn method_name(m: Method) -> &'static str {
    match m {
        Method::Get => "GET",
        Method::Post => "POST",
        Method::Patch => "PATCH",
        Method::Delete => "DELETE",
    }
}

/// The operation a request is for, by its method and its path's shape.
fn operation_of(method: &str, path: &str) -> Option<&'static Operation> {
    let path = path.strip_prefix("/v1")?;
    let segments: Vec<&str> = path.split('/').collect();
    OPERATIONS.iter().find(|op| {
        let shape: Vec<&str> = op.path.split('/').collect();
        method_name(op.method) == method
            && shape.len() == segments.len()
            && shape
                .iter()
                .zip(&segments)
                .all(|(s, p)| s == p || (s.starts_with('{') && !p.is_empty()))
    })
}

fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                out.push(u8::from_str_radix(&text[i + 1..i + 3], 16).unwrap());
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap()
}

/// A query parameter's text as the JSON value its schema describes: a query carries only
/// text, so an integer or a boolean is read from it, as the server does.
fn typed(schema: &Value, text: &str) -> Value {
    let types: Vec<&str> = match &schema["type"] {
        Value::String(t) => vec![t.as_str()],
        Value::Array(ts) => ts.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    if types.contains(&"integer") {
        text.parse::<i64>()
            .map_or_else(|_| json!(text), Value::from)
    } else if types.contains(&"boolean") {
        text.parse::<bool>()
            .map_or_else(|_| json!(text), Value::from)
    } else {
        json!(text)
    }
}

/// Whether `request` is valid against the document: its operation's body schema, or no
/// body for an operation without one, and every query parameter declared, given as its
/// schema says and present when required.
fn check_request(doc: &Value, request: &Seen) -> Result<&'static Operation, String> {
    let (path, query) = request
        .target
        .split_once('?')
        .unwrap_or((request.target.as_str(), ""));
    let op = operation_of(&request.method, path)
        .ok_or_else(|| format!("{} {path} is no operation", request.method))?;
    let at = |e: String| format!("{} ({} {}): {e}", op.id, request.method, request.target);
    match (op.body, request.body.is_empty()) {
        // An import's body depends on its format, and a plan is any text.
        (Some("ExportLine"), false) if query.contains("from=markdown") => {}
        (Some("ExportLine"), false) => {
            let line_schema = if query.contains("from=beads") {
                "BeadsIssue"
            } else {
                "ExportLine"
            };
            for line in request.body.split_inclusive(|b| *b == b'\n') {
                let json: Value = serde_json::from_slice(line).map_err(|e| at(e.to_string()))?;
                // Passed over, so it has no schema.
                if line_schema == "BeadsIssue" && json["_type"] == "memory" {
                    continue;
                }
                validate(
                    doc,
                    &json!({"$ref": format!("#/components/schemas/{line_schema}")}),
                    &json,
                )
                .map_err(|e| at(format!("{e}\n{json}")))?;
            }
        }
        (Some(body), false) => {
            let json: Value =
                serde_json::from_slice(&request.body).map_err(|e| at(e.to_string()))?;
            validate(
                doc,
                &json!({"$ref": format!("#/components/schemas/{body}")}),
                &json,
            )
            .map_err(|e| at(format!("{e}\n{json}")))?;
        }
        (Some(_), true) => return Err(at("no body".to_owned())),
        (None, false) => return Err(at("a body, where it takes none".to_owned())),
        (None, true) => {}
    }
    let pairs: Vec<(String, String)> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (percent_decoded(k), percent_decoded(v))
        })
        .collect();
    let declared = serde_json::to_value(op.query_parameters()).unwrap();
    let declared = declared.as_array().unwrap();
    for (name, _) in &pairs {
        if !declared.iter().any(|p| p["name"] == name.as_str()) {
            return Err(at(format!("the query parameter `{name}` isn't declared")));
        }
    }
    for param in declared {
        let name = param["name"].as_str().unwrap();
        let schema = &param["schema"];
        let values: Vec<&str> = pairs
            .iter()
            .filter(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
            .collect();
        let instance = match (schema["type"].as_str(), &values[..]) {
            (_, []) if param["required"] == true => {
                return Err(at(format!("`{name}` is required")));
            }
            (_, []) => continue,
            (Some("array"), many) => many.iter().map(|v| typed(&schema["items"], v)).collect(),
            (_, [one]) => typed(schema, one),
            (_, _) => return Err(at(format!("`{name}` is given more than once"))),
        };
        validate(doc, schema, &instance).map_err(|e| at(format!("{name}: {e}")))?;
    }
    Ok(op)
}

/// Runs on a rig, besides the cases: the requests no case makes, an optional field given
/// and left out alike.
const MORE: &[(&str, Case)] = &[
    ("doctor", |r| r.run(&["--json", "doctor"])),
    ("import a plan", |r| {
        let plan = super::golden::dir().join("../fixtures/import/plan.md");
        let plan = plan.canonicalize().unwrap();
        r.run(&[
            "--project",
            "relay",
            "import",
            "--from",
            "markdown",
            plan.to_str().unwrap(),
        ])
    }),
    ("defer and clear it", |r| {
        r.add_project("uwb");
        r.create("uwb", "Later");
        r.json(&["defer", "uwb-1", "--until", "2027-01-01T09:00:00Z"]);
        r.run(&["--json", "defer", "uwb-1", "--clear"])
    }),
    ("create under a parent, blocking another", |r| {
        r.add_project("uwb");
        r.json(&["--project", "uwb", "create", "The epic", "--kind", "epic"]);
        r.create("uwb", "Second");
        r.run(&[
            "--json",
            "--project",
            "uwb",
            "create",
            "Third",
            "--parent",
            "uwb-1",
            "--blocks",
            "uwb-2",
            "--file",
            "src/a.rs",
        ])
    }),
    (
        "claim the next task of a project, then edit and release it",
        |r| {
            r.add_project("uwb");
            r.create("uwb", "First");
            let claim = r.json(&[
                "--agent",
                "w-1",
                "--project",
                "uwb",
                "claim",
                "--lease",
                "5m",
            ]);
            let token = claim["token"].as_str().unwrap().to_owned();
            r.json(&["--agent", "w-1", "renew", "uwb-1", "--token", &token]);
            r.json(&[
                "edit",
                "uwb-1",
                "--body",
                "more",
                "--label",
                "-ui",
                "--acceptance",
                "a test",
                "--force",
            ]);
            r.run(&[
                "--json", "--agent", "w-1", "release", "uwb-1", "--token", &token,
            ])
        },
    ),
    (
        "block a held task by force, then list the blocked ones as an agent",
        |r| {
            r.add_project("uwb");
            r.create("uwb", "First");
            r.claim("w-1", "uwb-1");
            r.json(&[
                "--agent", "w-2", "block", "uwb-1", "--force", "--on", "task", "--reason", "r",
            ]);
            r.json(&["--agent", "w-2", "list", "--mine"]);
            r.run(&[
                "--json",
                "--project",
                "uwb",
                "list",
                "--status",
                "blocked",
                "--status",
                "open",
            ])
        },
    ),
    (
        "close with a token, ready with labels and a limit-free search",
        |r| {
            r.add_project("uwb");
            r.json(&["--project", "uwb", "create", "First", "--label", "ui"]);
            let token = r.claim("w-1", "uwb-1");
            r.json(&[
                "--agent",
                "w-1",
                "close",
                "uwb-1",
                "--token",
                &token,
                "--outcome",
                "done",
            ]);
            r.json(&["--project", "uwb", "ready", "--label", "ui"]);
            r.run(&["--json", "--project", "uwb", "search", "First"])
        },
    ),
    ("show and change a roadmap in every other way", |r| {
        plan(r);
        let run = |args: &[&str]| r.json(args);
        run(&["roadmap", "uwb-3"]);
        run(&["--project", "uwb", "roadmap", "--closed"]);
        for date in ["--at", "--since"] {
            run(&[
                "--project",
                "uwb",
                "roadmap",
                date,
                "2026-11-24T00:00:00.05Z",
            ]);
        }
        run(&[
            "roadmap",
            "init",
            "--epic",
            "uwb-1",
            "--adopt",
            "uwb-3",
            "--dry-run",
        ]);
        for to in [
            &["--under", "uwb-2"][..],
            &["--before", "uwb-4"],
            &["--after", "uwb-4"],
            &["--out"],
        ] {
            let mut args = vec!["roadmap", "place", "uwb-5", "--reason", "r"];
            args.extend_from_slice(to);
            run(&args);
        }
        r.run(&["--project", "uwb", "roadmap", "--markdown"])
    }),
    ("export the seeded database", |r| {
        r.add_project("uwb");
        r.create("uwb", "First");
        r.run(&["export"])
    }),
];

/// The operations whose CLI commands are still stubs (docs/roadmap.md: `watch`, `inbox`,
/// `push` and the stream, R4's), and `listEvents`, which `show --events` doesn't use. When one
/// is built, its requests are checked here too.
const NOT_SENT_YET: &[&str] = &["listEvents", "streamEvents", "unsubscribe", "clearPush"];

/// The operations only the procedure commands send.
const PROCEDURE_OPERATIONS: &[&str] = &[
    "defineProcedure",
    "listProcedures",
    "getProcedure",
    "startProcedure",
    "detachProcedure",
    "reportStep",
    "checkGate",
    "raiseDecision",
    "answerDecision",
    "listRuns",
];

#[test]
fn every_request_the_cli_sends_is_valid_against_the_document() {
    let doc = document();
    let mut sent = BTreeSet::new();
    let mut requests = 0;
    let mut record = |name: &str, rig: &Rig, case: &dyn Fn(&Rig) -> super::rig::Run| {
        let recorder = Recorder::start(rig.server());
        rig.point_at(&recorder.url, MACHINE_TOKEN);
        // What the run printed is the cases' own tests' concern. A case that points the
        // CLI elsewhere (a stub, a closed port) sends nothing here.
        case(rig);
        for request in recorder.take() {
            let op = check_request(&doc, &request).unwrap_or_else(|e| panic!("{name}: {e}"));
            sent.insert(op.id);
            requests += 1;
        }
    };
    for (name, case) in CASES.iter().chain(MORE) {
        record(name, &Rig::new(), case);
    }
    // The procedure commands' cases, over the real store; without SurrealDB, their
    // operations are left unsent.
    let procedures = super::procedures::runs_of_every_case(|name, rig, case| {
        record(name, rig, case);
    });
    assert!(requests > 100, "only {requests} requests");
    let unsent: Vec<&str> = OPERATIONS
        .iter()
        .map(|op| op.id)
        .filter(|id| !sent.contains(id))
        .collect();
    let mut expected: Vec<&str> = NOT_SENT_YET.to_vec();
    if !procedures {
        expected = OPERATIONS
            .iter()
            .map(|op| op.id)
            .filter(|id| NOT_SENT_YET.contains(id) || PROCEDURE_OPERATIONS.contains(id))
            .collect();
    }
    assert_eq!(unsent, expected);
}

/// The request check fails on what the document refuses: a `null` where none is allowed,
/// a value of the wrong shape, an undeclared field or parameter, a status no task has.
#[test]
fn the_check_of_a_request_can_fail() {
    let doc = document();
    let body = |method: &str, target: &str, body: Value| Seen {
        method: method.to_owned(),
        target: target.to_owned(),
        body: serde_json::to_vec(&body).unwrap(),
    };
    let read = |target: &str| Seen {
        method: "GET".to_owned(),
        target: target.to_owned(),
        body: Vec::new(),
    };
    for (good, ok) in [
        (
            body("POST", "/v1/tasks/uwb-1/defer", json!({"until": null})),
            true,
        ),
        (
            body("POST", "/v1/tasks/uwb-1/claim", json!({"lease": null})),
            true,
        ),
        (
            body(
                "POST",
                "/v1/tasks/uwb-1/close",
                json!({"outcome": "done", "token": null}),
            ),
            true,
        ),
        (
            read("/v1/tasks?status=open&status=in_progress&claimed_by=mac%3Aw-1"),
            true,
        ),
        (read("/v1/tasks/uwb-1?events=true"), true),
        (
            body("POST", "/v1/tasks/uwb-1/close", json!({"outcome": null})),
            false,
        ),
        (
            body(
                "POST",
                "/v1/tasks/uwb-1/defer",
                json!({"until": "tomorrow"}),
            ),
            false,
        ),
        (
            body(
                "POST",
                "/v1/tasks/uwb-1/claim",
                json!({"lease": null, "extra": 1}),
            ),
            false,
        ),
        (
            body("POST", "/v1/tasks/uwb-1/claim", json!({"lease": 15})),
            false,
        ),
        (read("/v1/tasks?status=frozen"), false),
        (read("/v1/tasks?project=UWB"), false),
        (read("/v1/tasks?claimed_by=w-1"), false),
        (read("/v1/ready?limit=0"), false),
        (read("/v1/ready?order=new"), false),
        (read("/v1/search?project=uwb"), false),
        (read("/v1/tasks/uwb-1/unblock"), false),
        (body("POST", "/v1/tasks/uwb-1/unblock", json!({})), false),
    ] {
        let got = check_request(&doc, &good);
        assert_eq!(got.is_ok(), ok, "{good:?}: {got:?}");
    }
}

/// The export's lines, made as the export makes them, from the projects, tasks, edges and
/// notes the server holds after a day's work, are each a valid `ExportLine`; and one
/// whose `record` doesn't say what it holds is not.
#[test]
fn export_lines_of_what_the_server_holds_are_valid_against_the_document() {
    let rig = Rig::new();
    rig.add_project("uwb");
    rig.init_repo("git@github.com:aacruzgon/uwb.git");
    rig.json(&["project", "map", "uwb"]);
    for title in ["Open", "Held", "Blocked", "Closed", "Deferred", "Epic"] {
        rig.create("uwb", title);
    }
    rig.claim("w-1", "uwb-2");
    rig.json(&[
        "block",
        "uwb-3",
        "--on",
        "external",
        "--reason",
        "the vendor",
    ]);
    rig.json(&[
        "close",
        "uwb-4",
        "--force",
        "--outcome",
        "wontfix",
        "--report",
        "not needed",
    ]);
    rig.json(&["defer", "uwb-5", "--until", "2027-01-01"]);
    rig.json(&["link", "uwb-1", "blocks", "uwb-5"]);
    rig.json(&["link", "uwb-1", "relates_to", "uwb-2"]);
    for kind in ["progress", "finding", "question", "report"] {
        rig.run_with(&["--json", "note", "uwb-1", "--kind", kind], "a note", &[])
            .document();
    }

    let mut lines = Vec::new();
    let projects: ProjectList = serde_json::from_value(rig.json(&["project", "list"])).unwrap();
    assert_eq!(projects.projects[0].repos.len(), 1);
    lines.extend(projects.projects.into_iter().map(ExportLine::Project));
    let mut edges = Vec::new();
    for n in 1..=6 {
        let id = format!("uwb-{n}");
        let detail: TaskDetail =
            serde_json::from_value(rig.json(&["show", &id, "--notes"])).unwrap();
        lines.extend(detail.notes.into_iter().flatten().map(ExportLine::Note));
        for link in detail.links {
            if !edges.contains(&link) {
                edges.push(link);
            }
        }
        lines.push(ExportLine::Task(Box::new(detail.task)));
    }
    assert_eq!(edges.len(), 2);
    lines.extend(edges.into_iter().map(ExportLine::Link));

    let doc = document();
    let line_schema = json!({"$ref": "#/components/schemas/ExportLine"});
    let mut records = BTreeSet::new();
    for line in &lines {
        let json = serde_json::to_value(line).unwrap();
        validate(&doc, &line_schema, &json).unwrap_or_else(|e| panic!("{e}\n{json}"));
        records.insert(json["record"].as_str().unwrap().to_owned());
        // A line whose `record` names another kind, or none, isn't valid.
        let mut mislabelled = json.clone();
        mislabelled["record"] = json!(if json["record"] == "note" {
            "task"
        } else {
            "note"
        });
        assert!(
            validate(&doc, &line_schema, &mislabelled).is_err(),
            "{mislabelled}"
        );
        let mut unlabelled = json.clone();
        unlabelled.as_object_mut().unwrap().remove("record");
        assert!(
            validate(&doc, &line_schema, &unlabelled).is_err(),
            "{unlabelled}"
        );
    }
    assert_eq!(
        records,
        ["link", "note", "project", "task"].map(String::from).into()
    );
    assert!(lines.len() > 12, "{}", lines.len());
}
