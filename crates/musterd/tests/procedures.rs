//! The procedure and decision operations through `musterd`'s routes on the real store, against a
//! throwaway SurrealDB 4.0.1 (docs/procedures.md). Each answer is validated against the schema
//! `openapi.yaml` gives its operation: `tests/contract.rs` can't, since it runs over `MemStore`,
//! which keeps no runs. And what `GET /v1/stream` gives of a note from outside, whose event only
//! the real store writes as production does. Skipped without a `surreal` binary unless `MUSTER_REQUIRE_SURREAL=1`.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, header};
use http_body_util::BodyExt as _;
use jiff::{SignedDuration, Timestamp};
use muster_core::Versionstamp;
use muster_store::{ConnectOptions, Connection, Credentials, Password, SurrealStore, migrate};
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};
use musterd::auth::{Auth, FixedPeers, MachineTokens, TokenHash, UserId};
use musterd::config::Config;
use musterd::{AppState, Backoff, notifier, router, start_store};
use serde_json::{Value, json};
use tower::ServiceExt as _;

const ORCH: &str = "mac:orch";
const WORKER: &str = "mac:worker";
const AUDITOR: &str = "mac:auditor";
const PERSON: &str = "mac:human";
const HEAD: &str = "1111111111111111111111111111111111111111";

fn as_user(server: &ScratchServer, login: &Login) -> ConnectOptions {
    muster_testkit::surreal::patient(ConnectOptions::new(
        format!("ws://{}", server.address()),
        NAMESPACE,
        DATABASE,
        Credentials::Database {
            username: login.username.clone(),
            password: Password::new(login.password.clone()),
        },
    ))
}

/// `musterd`'s routes on a migrated scratch server, with the document they are checked against.
struct Rig {
    server: ScratchServer,
    dir: tempfile::TempDir,
    app: Router,
    state: AppState<SurrealStore>,
    spec: Value,
    /// How many minutes `musterd`'s clock is ahead of the real one: none, unless a test says so.
    ahead: Arc<AtomicI64>,
}

/// `None` to skip.
async fn rig() -> Option<Rig> {
    rig_with("").await
}

/// The same, with `extra` lines at the top of `musterd`'s config; `{dir}` in them is the
/// rig's temporary directory.
async fn rig_with(extra: &str) -> Option<Rig> {
    rig_on(extra, None).await
}

/// The same, over a store that takes replies of at most `max_reply` bytes, if it says so.
async fn rig_on(extra: &str, max_reply: Option<usize>) -> Option<Rig> {
    let server = ScratchServer::start_or_skip(Storage::Memory).await?;
    let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    let backoff = Backoff {
        first: Duration::from_millis(50),
        max: Duration::from_millis(200),
    };
    let mut options = as_user(&server, server.musterd().unwrap());
    options.max_reply = max_reply.unwrap_or(options.max_reply);
    let store = start_store(options, backoff).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let extra = extra.replace("{dir}", &dir.path().display().to_string());
    let text = format!(
        "{extra}bind = \"127.0.0.1:7070\"\nallowed_peers = [\"host-b\"]\n\
         machine_tokens = \"{}\"\ndatabase_url = \"ws://{}\"\ndatabase_user = \"musterd\"\n\
         notifier_cursor = \"{}\"\nnotifier_batch = \"PT0.01S\"\n",
        dir.path().join("machine-tokens.toml").display(),
        server.address(),
        dir.path().join("cursor").display(),
    );
    let config = Config::parse(&text, Path::new("musterd.toml"), None).unwrap();
    let peers = FixedPeers::new().with(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        "host-b",
        Some(UserId(1001)),
    );
    let tokens = MachineTokens::new([("mac".parse().unwrap(), TokenHash::of("mac-token"))]);
    let auth = Arc::new(Auth::for_config(peers, &config, Arc::new(tokens)));
    let ahead = Arc::new(AtomicI64::new(0));
    let minutes = Arc::clone(&ahead);
    let state = AppState::new(Arc::new(store), config).with_clock(Arc::new(move || {
        Timestamp::now() + SignedDuration::from_mins(minutes.load(Ordering::Relaxed))
    }));
    let app = router(state.clone(), auth);
    let spec = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../openapi.yaml");
    let spec = yaml_serde::from_str(&std::fs::read_to_string(spec).unwrap()).unwrap();
    let rig = Rig {
        server,
        dir,
        app,
        state,
        spec,
        ahead,
    };
    let project = json!({"key": "uwb", "name": "UWB"});
    rig.call(ORCH, "addProject", "/projects", Some(project), 201)
        .await;
    Some(rig)
}

impl Rig {
    /// Calls `operation` at `path` as `who`, expects `status`, and validates the answer
    /// against the operation's own schema for it.
    async fn call(
        &self,
        who: &str,
        operation: &str,
        path: &str,
        body: Option<Value>,
        status: u16,
    ) -> Value {
        self.call_from(who, None, operation, path, body, status)
            .await
    }

    async fn call_from(
        &self,
        who: &str,
        launcher: Option<&str>,
        operation: &str,
        path: &str,
        body: Option<Value>,
        status: u16,
    ) -> Value {
        let body = body.map(|b| ("application/json", b.to_string()));
        let (got, bytes) = self.send(who, launcher, path, body).await;
        let answer: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        assert_eq!(got, status, "{operation} {path}: {answer}");
        if (200..300).contains(&got) {
            self.validate(operation, status, &answer);
        }
        answer
    }

    /// Sends a write of `body`, its type and its text, or a read if there is none. The answer's
    /// status and bytes.
    async fn send(
        &self,
        who: &str,
        launcher: Option<&str>,
        path: &str,
        body: Option<(&str, String)>,
    ) -> (u16, Vec<u8>) {
        static KEYS: AtomicU32 = AtomicU32::new(0);
        let method = if body.is_some() { "POST" } else { "GET" };
        let mut request = Request::builder()
            .method(method)
            .uri(format!("/v1{path}"))
            .header(header::AUTHORIZATION, "Bearer mac-token")
            .header("muster-agent", who);
        if let Some(launcher) = launcher {
            request = request.header("muster-agent-launcher", launcher);
        }
        if let Some((kind, _)) = &body {
            let key = KEYS.fetch_add(1, Ordering::Relaxed);
            request = request
                .header(header::CONTENT_TYPE, *kind)
                .header("idempotency-key", format!("\"p-{key}\""));
        }
        let body = body.map_or_else(Body::empty, |(_, text)| Body::from(text));
        let mut request = request.body(body).unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, 40000))));
        let response = self.app.clone().oneshot(request).await.unwrap();
        let got = response.status().as_u16();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (got, bytes.to_vec())
    }

    /// What `GET /v1/stream` sends `who` from the feed's start, up to the end of the event that
    /// holds `last`.
    async fn stream_until(&self, who: &str, last: &str) -> String {
        let mut request = Request::builder()
            .uri("/v1/stream")
            .header(header::AUTHORIZATION, "Bearer mac-token")
            .header("muster-agent", who)
            .header("last-event-id", "0.0")
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, 40000))));
        let response = self.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status().as_u16(), 200);
        let mut body = response.into_body();
        let mut text = String::new();
        let read = async {
            while !(text.contains(last) && text.ends_with("\n\n")) {
                let frame = body.frame().await.expect("the stream goes on").unwrap();
                if let Ok(data) = frame.into_data() {
                    text.push_str(std::str::from_utf8(&data).unwrap());
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(60), read)
            .await
            .unwrap_or_else(|_| panic!("no {last} in the stream"));
        text
    }

    /// Checks `answer` against the schema of `operation`'s answer with this status.
    fn validate(&self, operation: &str, status: u16, answer: &Value) {
        let (path, method) = self.spec["paths"]
            .as_object()
            .unwrap()
            .iter()
            .flat_map(|(path, item)| {
                item.as_object()
                    .unwrap()
                    .iter()
                    .map(move |(method, op)| (path, method, op))
            })
            .find(|(_, _, op)| op["operationId"] == json!(operation))
            .map_or_else(
                || panic!("{operation} isn't in openapi.yaml"),
                |(path, method, _)| (path.replace('~', "~0").replace('/', "~1"), method),
            );
        // A pointer in a URI's fragment: a path template's braces are escaped there.
        let path = path.replace('{', "%7B").replace('}', "%7D");
        let mut schema = self.spec.clone();
        schema["$ref"] = json!(format!(
            "#/paths/{path}/{method}/responses/{status}/content/application~1json/schema"
        ));
        let schema = jsonschema::draft202012::options()
            .should_validate_formats(true)
            .build(&schema)
            .unwrap();
        let wrong: Vec<String> = schema
            .iter_errors(answer)
            .map(|e| format!("{}: {e}", e.instance_path()))
            .collect();
        assert!(wrong.is_empty(), "{operation}: {wrong:?}\n{answer}");
    }

    async fn report(&self, who: &str, task: &str, step: &str, body: Value, status: u16) -> Value {
        let path = format!("/tasks/{task}/procedure/steps/{step}");
        self.call(who, "reportStep", &path, Some(body), status)
            .await
    }

    async fn claim(&self, who: &str, task: &str) -> Value {
        let path = format!("/tasks/{task}/claim");
        let granted = self
            .call(who, "claimTask", &path, Some(json!({})), 200)
            .await;
        granted["token"].clone()
    }

    async fn show(&self, task: &str) -> Value {
        let path = format!("/tasks/{task}");
        self.call(ORCH, "showTask", &path, None, 200).await["task"].clone()
    }
}

fn pr() -> Value {
    json!({
        "name": "pr", "description": "A code task from claim to merge",
        "head": "head", "on_new_head": "ci", "start": {"evidence": {"issue": "int"}},
        "step": [
            {"name": "build", "kind": "work", "evidence": {"head": "sha"}, "next": "ci"},
            {"name": "ci", "kind": "check", "by": "not_author", "evidence": {"head": "sha"},
             "checks": ["check", "check-macos"], "next": "audit", "on_fail": "build"},
            {"name": "audit", "kind": "task", "evidence": {"head": "sha"},
             "task": {"title": "Audit {title}", "labels": ["audit"], "body": "Audit {head}.",
                      "exclude": "authors"},
             "next": "decisions", "on_fail": "build"},
            {"name": "decisions", "kind": "decision", "next": "merge", "on_fail": "build"},
            {"name": "merge", "kind": "record", "by": "not_author", "breach": true,
             "evidence": {"head": "sha"}}
        ]
    })
}

/// Every operation, in the order an orchestrator, a worker, an auditor and a person use them,
/// from the definition to the task's close.
#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "one run, by every operation an orchestrator, a worker, an auditor and a person use"
)]
async fn every_procedure_operation_answers_as_its_schema_says() {
    let Some(rig) = rig().await else {
        return;
    };
    let procedures = "/projects/uwb/procedures";
    let defined = rig
        .call(ORCH, "defineProcedure", procedures, Some(pr()), 200)
        .await;
    assert_eq!(defined["version"], json!(1));
    assert_eq!(
        defined["definition"]["step"][2]["task"]["exclude"],
        json!("authors")
    );
    // The checks come back in the order they were given, and a step that names none has none.
    assert_eq!(
        defined["definition"]["step"][1]["checks"],
        json!(["check", "check-macos"])
    );
    assert_eq!(defined["definition"]["step"][0].get("checks"), None);
    let mut named = pr();
    named["step"][0]["checks"] = json!(["check"]);
    let refused = rig
        .call(ORCH, "defineProcedure", procedures, Some(named), 422)
        .await;
    let detail = refused["detail"].as_str().unwrap();
    assert!(detail.contains("invalid checks at build"), "{detail}");
    // `start` may be left out, or `null`.
    let bare = json!({"name": "bare", "start": null, "step": [{"name": "go", "kind": "work"}]});
    rig.call(ORCH, "defineProcedure", procedures, Some(bare), 200)
        .await;
    let broken = json!({"name": "pr", "step": [{"name": "go", "kind": "work", "next": "go"}]});
    let refused = rig
        .call(ORCH, "defineProcedure", procedures, Some(broken), 422)
        .await;
    assert_eq!(refused["code"], json!(1));
    let listed = rig
        .call(ORCH, "listProcedures", procedures, None, 200)
        .await;
    assert_eq!(listed["procedures"][1], defined);
    let one = format!("{procedures}/pr?version=1");
    let shown = rig.call(ORCH, "getProcedure", &one, None, 200).await;
    assert_eq!(shown, defined);
    for missing in ["pr?version=2", "rp"] {
        let path = format!("{procedures}/{missing}");
        rig.call(ORCH, "getProcedure", &path, None, 404).await;
    }

    // Created with a run, and refused whole without the evidence the run needs.
    let task = |evidence: Value| json!({"project": "uwb", "title": "Fix it", "procedure": "pr", "evidence": evidence});
    rig.call(ORCH, "createTask", "/tasks", Some(task(json!({}))), 422)
        .await;
    let created = rig
        .call(
            ORCH,
            "createTask",
            "/tasks",
            Some(task(json!({"issue": 9}))),
            201,
        )
        .await;
    assert_eq!(created["id"], json!("uwb-1"));
    assert_eq!(created["procedure"]["step"], json!("build"));
    let unnamed = json!({"project": "uwb", "title": "x", "evidence": {"issue": 9}});
    rig.call(ORCH, "createTask", "/tasks", Some(unnamed), 422)
        .await;

    let working = rig.claim(WORKER, "uwb-1").await;
    let passing = json!({"outcome": "pass", "evidence": {"head": HEAD}, "report": "built",
        "token": working});
    let both = json!({"outcome": "pass", "evidence": {"head": HEAD}, "report": "built",
        "token": working, "force": true});
    rig.report(WORKER, "uwb-1", "build", both, 422).await;
    let after_build = rig.report(WORKER, "uwb-1", "build", passing, 200).await;
    assert_eq!(after_build["procedure"]["authors"], json!([WORKER]));
    let green = json!({"outcome": "pass", "evidence": {"head": HEAD}});
    let author = rig.report(WORKER, "uwb-1", "ci", green.clone(), 422).await;
    assert_eq!(author["detail"], json!("an author can't give this verdict"));
    let passed = rig.report(ORCH, "uwb-1", "ci", green.clone(), 200).await;
    assert_eq!(passed["procedure"]["awaits"], json!("uwb-2"));
    let done = json!({"outcome": "done", "token": working});
    let live = rig
        .call(WORKER, "closeTask", "/tasks/uwb-1/close", Some(done), 422)
        .await;
    assert!(
        live["detail"]
            .as_str()
            .unwrap()
            .contains("the run is at audit")
    );

    for query in ["", "?project=uwb&procedure=pr&step=audit"] {
        let runs = rig
            .call(ORCH, "listRuns", &format!("/runs{query}"), None, 200)
            .await;
        assert_eq!(runs["runs"][0]["task"], json!("uwb-1"));
        assert_eq!(runs["runs"].as_array().unwrap().len(), 1);
    }
    let gate = async |step: &str| {
        let path = format!("/tasks/uwb-1/procedure/gate/{step}");
        rig.call(ORCH, "checkGate", &path, None, 200).await
    };
    let shut = gate("merge").await;
    assert_eq!(
        shut,
        json!({"allowed": false, "reason": "the run is at audit, not merge"})
    );

    let decisions = "/tasks/uwb-1/decisions";
    let question = json!({"question": "Ship it?", "options": ["yes", "no"]});
    let raised = rig
        .call(WORKER, "raiseDecision", decisions, Some(question), 200)
        .await;
    assert_eq!((&raised["n"], &raised["to"]), (&json!(1), &json!("person")));
    let auditing = rig.claim(AUDITOR, "uwb-2").await;
    let verdict = json!({"outcome": "pass", "evidence": {"head": HEAD}, "token": auditing});
    let waiting = rig.report(AUDITOR, "uwb-1", "audit", verdict, 200).await;
    assert_eq!(waiting["procedure"]["step"], json!("decisions"));
    let yes = json!({"answer": "yes"});
    let first = format!("{decisions}/1");
    // Named `human` by a launcher is no person.
    let launched = rig.call_from(
        PERSON,
        Some("rex-agent"),
        "answerDecision",
        &first,
        Some(yes.clone()),
        422,
    );
    launched.await;
    for (path, status) in [
        ("/tasks/uwb-1/decisions/2", 404),
        ("/tasks/uwb-1/decisions/0", 422),
    ] {
        rig.call(PERSON, "answerDecision", path, Some(yes.clone()), status)
            .await;
    }
    let answered = rig
        .call(PERSON, "answerDecision", &first, Some(yes), 200)
        .await;
    assert_eq!(answered["answered_by"], json!(PERSON));
    assert_eq!(gate("merge").await, json!({"allowed": true}));
    let path = "/tasks/uwb-1/procedure/gate/merge";
    let authors = rig.call(WORKER, "checkGate", path, None, 200).await;
    assert_eq!(
        authors,
        json!({"allowed": false, "reason": "an author can't give this verdict"})
    );

    let merged = rig.report(ORCH, "uwb-1", "merge", green, 200).await;
    assert_eq!(
        (&merged["status"], &merged["report"]),
        (&json!("closed"), &json!("built"))
    );
    assert_eq!(merged["procedure"]["ended"], json!("done"));

    // Started on a task that exists, given a new head whatever step the path names, and detached.
    let plain = json!({"project": "uwb", "title": "Later"});
    rig.call(ORCH, "createTask", "/tasks", Some(plain), 201)
        .await;
    let start = json!({"name": "pr", "evidence": {"issue": 10}});
    let path = "/tasks/uwb-3/procedure";
    rig.call(ORCH, "startProcedure", path, Some(start.clone()), 200)
        .await;
    rig.call(ORCH, "startProcedure", path, Some(start), 422)
        .await;
    let new_head = json!({"outcome": "head", "evidence": {"head": HEAD}});
    let told = rig.report(ORCH, "uwb-3", "any-step", new_head, 200).await;
    assert_eq!(told["procedure"]["head"], json!(HEAD));
    let detach = json!({"reason": "by hand"});
    let path = "/tasks/uwb-3/procedure/detach";
    let detached = rig
        .call(ORCH, "detachProcedure", path, Some(detach), 200)
        .await;
    assert_eq!(detached["procedure"]["ended"], json!("detached"));
    assert_eq!(rig.show("uwb-3").await["status"], json!("open"));
}

/// The gate takes its caller from the request, as a report does: its name, and its launcher, so
/// one that calls itself `human` from a launcher is no person there either.
#[tokio::test(flavor = "multi_thread")]
async fn a_gate_only_a_person_passes_is_shut_to_a_launched_caller() {
    let Some(rig) = rig().await else {
        return;
    };
    let signed = json!({"name": "signed", "step": [
        {"name": "go", "kind": "work", "next": "sign"},
        {"name": "sign", "kind": "record", "by": "person"}
    ]});
    let procedures = "/projects/uwb/procedures";
    rig.call(ORCH, "defineProcedure", procedures, Some(signed), 200)
        .await;
    let task = json!({"project": "uwb", "title": "x", "procedure": "signed"});
    rig.call(ORCH, "createTask", "/tasks", Some(task), 201)
        .await;
    let done = json!({"outcome": "pass", "report": "done", "force": true});
    rig.report(ORCH, "uwb-1", "go", done, 200).await;
    let shut = json!({"allowed": false, "reason": "the caller may not report this step"});
    for (who, launcher, answer) in [
        (PERSON, None, json!({"allowed": true})),
        (PERSON, Some("rex-agent"), shut.clone()),
        (ORCH, None, shut),
    ] {
        let path = "/tasks/uwb-1/procedure/gate/sign";
        let asked = rig
            .call_from(who, launcher, "checkGate", path, None, 200)
            .await;
        assert_eq!(asked, answer, "{who} {launcher:?}");
    }
}

/// A pass of a `task` step the run isn't at, without the token of that step's task, is refused
/// as the wrong step: the run has no round of it to call void.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_of_a_task_step_the_run_is_not_at_says_where_the_run_is() {
    let Some(rig) = rig().await else {
        return;
    };
    let procedures = "/projects/uwb/procedures";
    rig.call(ORCH, "defineProcedure", procedures, Some(pr()), 200)
        .await;
    let task = json!({"project": "uwb", "title": "x", "procedure": "pr", "evidence": {"issue": 9}});
    rig.call(ORCH, "createTask", "/tasks", Some(task), 201)
        .await;
    let working = rig.claim(WORKER, "uwb-1").await;
    let built = json!({"outcome": "pass", "evidence": {"head": HEAD}, "report": "built",
        "token": working});
    rig.report(WORKER, "uwb-1", "build", built, 200).await;
    let green = json!({"outcome": "pass", "evidence": {"head": HEAD}});
    let refused = async |step: &str| {
        let answer = rig.report(AUDITOR, "uwb-1", step, green.clone(), 422).await;
        (answer["code"].clone(), answer["detail"].clone())
    };
    let early = refused("audit").await;
    assert_eq!(early, (json!(1), json!("the run is at ci, not audit")));

    // And one it has passed, whether the report is the accepted one again or another.
    rig.report(ORCH, "uwb-1", "ci", green.clone(), 200).await;
    let auditing = rig.claim(AUDITOR, "uwb-2").await;
    let verdict = json!({"outcome": "pass", "evidence": {"head": HEAD}, "token": auditing});
    rig.report(AUDITOR, "uwb-1", "audit", verdict, 200).await;
    let late = refused("audit").await;
    assert_eq!(late, (json!(1), json!("the run is at merge, not audit")));
}

/// The notifier says `ready` for a task somebody can start. One whose run waits at a check isn't,
/// though its last blocker closes, and an audit is once its step spawns it.
#[tokio::test(flavor = "multi_thread")]
async fn a_task_whose_run_waits_is_not_announced_as_ready() {
    let Some(rig) = rig().await else {
        return;
    };
    let cursor = rig.dir.path().join("cursor");
    notifier::write_cursor(&cursor, Versionstamp::at(Timestamp::now()).unwrap()).unwrap();
    let subscription = json!({"notices": ["ready"]});
    rig.call(ORCH, "subscribe", "/subscriptions", Some(subscription), 200)
        .await;
    rig.call(
        ORCH,
        "defineProcedure",
        "/projects/uwb/procedures",
        Some(pr()),
        200,
    )
    .await;
    // uwb-1 blocks uwb-2, whose run waits at `ci`, and uwb-3, which has none.
    for (title, extra) in [
        ("blocker", json!({})),
        (
            "waits",
            json!({"procedure": "pr", "evidence": {"issue": 9}}),
        ),
        ("plain", json!({})),
    ] {
        let mut task = json!({"project": "uwb", "title": title});
        task.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        rig.call(ORCH, "createTask", "/tasks", Some(task), 201)
            .await;
    }
    for to in ["uwb-2", "uwb-3"] {
        let link = json!({"kind": "blocks", "to": to});
        rig.call(ORCH, "linkTask", "/tasks/uwb-1/links", Some(link), 201)
            .await;
    }
    let built = json!({"outcome": "pass", "evidence": {"head": HEAD}, "report": "built",
        "force": true});
    rig.report(WORKER, "uwb-2", "build", built, 200).await;

    let running = tokio::spawn(notifier::run(rig.state.clone()));
    let close = json!({"outcome": "wontfix"});
    rig.call(ORCH, "closeTask", "/tasks/uwb-1/close", Some(close), 200)
        .await;
    let announced = async || -> Vec<String> {
        let inbox = rig
            .call(ORCH, "listInbox", "/inbox?after=0", None, 200)
            .await;
        let notices = inbox["notices"].as_array().unwrap().iter();
        notices
            .map(|n| n["task"].as_str().unwrap().to_owned())
            .collect()
    };
    let until = async |task: &str| {
        for _ in 0..100 {
            if announced().await.iter().any(|t| t == task) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("{task} was never announced: {:?}", announced().await);
    };
    until("uwb-3").await;
    // The close's notices are written together, so uwb-2's would be here with uwb-3's.
    assert!(!announced().await.contains(&"uwb-2".to_owned()));
    let green = json!({"outcome": "pass", "evidence": {"head": HEAD}});
    rig.report(ORCH, "uwb-2", "ci", green, 200).await;
    until("uwb-4").await;
    let all: BTreeSet<String> = announced().await.into_iter().collect();
    assert!(!all.contains("uwb-2"), "{all:?}");
    running.abort();
    let _ = running.await;
}

/// A task spawned for a round that is void isn't announced as ready when its last blocker
/// closes. The store never leaves one `open`: it is closed, or held until its holder closes it.
/// So this one is made by hand, as a restored or damaged database could have it.
#[tokio::test(flavor = "multi_thread")]
async fn a_task_spawned_for_a_void_round_is_not_announced_as_ready() {
    let Some(rig) = rig().await else {
        return;
    };
    let subscription = json!({"notices": ["ready"]});
    rig.call(ORCH, "subscribe", "/subscriptions", Some(subscription), 200)
        .await;
    let definition = pr();
    let path = "/projects/uwb/procedures";
    rig.call(ORCH, "defineProcedure", path, Some(definition), 200)
        .await;
    for (title, extra) in [
        ("blocker", json!({})),
        (
            "follows",
            json!({"procedure": "pr", "evidence": {"issue": 9}}),
        ),
    ] {
        let mut task = json!({"project": "uwb", "title": title});
        task.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        rig.call(ORCH, "createTask", "/tasks", Some(task), 201)
            .await;
    }
    let built = json!({"outcome": "pass", "evidence": {"head": HEAD}, "report": "built",
        "force": true});
    rig.report(WORKER, "uwb-2", "build", built, 200).await;
    let green = json!({"outcome": "pass", "evidence": {"head": HEAD}});
    rig.report(ORCH, "uwb-2", "ci", green, 200).await;
    // uwb-3 is the audit. Its round goes void with the run, which closes it; then it is made
    // `open` again by hand, behind the blocker.
    let detach = json!({"reason": "by hand"});
    let path = "/tasks/uwb-2/procedure/detach";
    rig.call(ORCH, "detachProcedure", path, Some(detach), 200)
        .await;
    let link = json!({"kind": "blocks", "to": "uwb-3"});
    rig.call(ORCH, "linkTask", "/tasks/uwb-1/links", Some(link), 201)
        .await;
    let plain = json!({"project": "uwb", "title": "plain"});
    rig.call(ORCH, "createTask", "/tasks", Some(plain), 201)
        .await;
    let link = json!({"kind": "blocks", "to": "uwb-4"});
    rig.call(ORCH, "linkTask", "/tasks/uwb-1/links", Some(link), 201)
        .await;
    let reopened = "UPDATE task:['uwb', 3] SET status = 'open', outcome = NONE, closed_at = NONE, \
                    report = NONE;";
    rig.server.sql(reopened).await.unwrap();
    let cursor = rig.dir.path().join("cursor");
    notifier::write_cursor(&cursor, Versionstamp::at(Timestamp::now()).unwrap()).unwrap();
    let running = tokio::spawn(notifier::run(rig.state.clone()));
    let close = json!({"outcome": "wontfix"});
    rig.call(ORCH, "closeTask", "/tasks/uwb-1/close", Some(close), 200)
        .await;
    let announced = async || -> Vec<String> {
        let inbox = rig
            .call(ORCH, "listInbox", "/inbox?after=0", None, 200)
            .await;
        let notices = inbox["notices"].as_array().unwrap().iter();
        notices
            .map(|n| n["task"].as_str().unwrap().to_owned())
            .collect()
    };
    // The close's notices are written together, so uwb-3's would be here with uwb-4's.
    for _ in 0..100 {
        if announced().await.iter().any(|t| t == "uwb-4") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let all = announced().await;
    assert!(all.contains(&"uwb-4".to_owned()), "{all:?}");
    assert!(!all.contains(&"uwb-3".to_owned()), "{all:?}");
    running.abort();
    let _ = running.await;
}

/// The answer that ends a run closes its task with the run's report, and the next search finds
/// it with no wait for the feed: the route hands the task over. The keeper never reads the feed
/// here, so only that hand-over can bring it.
#[tokio::test(flavor = "multi_thread")]
async fn the_answer_that_ends_a_run_hands_its_task_to_the_search_index() {
    let Some(rig) = rig_with("search_index = \"{dir}/search\"\n").await else {
        return;
    };
    rig.state.search().set_poll(Duration::from_secs(3600));
    drop(tokio::spawn(musterd::search_index::run(rig.state.clone())));
    tokio::time::timeout(Duration::from_secs(30), rig.state.search().wait_ready())
        .await
        .expect("the index is ready in time")
        .unwrap();
    let definition = json!({"name": "ask", "step": [
        {"name": "build", "kind": "work", "next": "decisions"},
        {"name": "decisions", "kind": "decision"}]});
    let path = "/projects/uwb/procedures";
    rig.call(ORCH, "defineProcedure", path, Some(definition), 200)
        .await;
    let task = json!({"project": "uwb", "title": "plain", "procedure": "ask"});
    rig.call(ORCH, "createTask", "/tasks", Some(task), 201)
        .await;
    let question = json!({"question": "Which?"});
    let path = "/tasks/uwb-1/decisions";
    rig.call(WORKER, "raiseDecision", path, Some(question), 200)
        .await;
    let built = json!({"outcome": "pass", "report": "quokka", "force": true});
    rig.report(WORKER, "uwb-1", "build", built, 200).await;
    let hits = async || -> usize {
        let found = rig
            .call(ORCH, "searchTasks", "/search?q=quokka", None, 200)
            .await;
        found["hits"].as_array().unwrap().len()
    };
    assert_eq!(
        hits().await,
        0,
        "the report is the run's, not yet the task's"
    );
    let answer = json!({"answer": "this"});
    let path = "/tasks/uwb-1/decisions/1";
    rig.call(PERSON, "answerDecision", path, Some(answer), 200)
        .await;
    assert_eq!(rig.show("uwb-1").await["status"], json!("closed"));
    assert_eq!(hits().await, 1);
}

// ---- The notices of a run ------------------------------------------------------------

const HEAD_2: &str = "2222222222222222222222222222222222222222";

/// A webhook's receiver on loopback: it refuses its first `refused` posts, and keeps the
/// notices of the others.
#[derive(Clone)]
struct Phone {
    refused: Arc<AtomicU32>,
    got: Arc<std::sync::Mutex<Vec<Value>>>,
}

async fn receive(
    axum::extract::State(phone): axum::extract::State<Phone>,
    axum::Json(batch): axum::Json<Value>,
) -> axum::http::StatusCode {
    let less = |n: u32| n.checked_sub(1);
    let refused = phone
        .refused
        .try_update(Ordering::SeqCst, Ordering::SeqCst, less);
    if refused.is_ok() {
        return axum::http::StatusCode::INTERNAL_SERVER_ERROR;
    }
    let notices = batch["notices"].as_array().unwrap().clone();
    phone.got.lock().unwrap().extend(notices);
    axum::http::StatusCode::NO_CONTENT
}

impl Phone {
    /// The phone and its URL.
    async fn new() -> (Self, String) {
        let phone = Self {
            refused: Arc::new(AtomicU32::new(0)),
            got: Arc::default(),
        };
        let app = Router::new()
            .route("/", axum::routing::post(receive))
            .with_state(phone.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (phone, url)
    }

    fn lines(&self) -> Vec<String> {
        self.got.lock().unwrap().iter().map(line).collect()
    }
}

/// A notice as its kind and its line.
fn line(notice: &Value) -> String {
    let text = |key: &str| notice[key].as_str().unwrap();
    format!("{}: {}", text("kind"), text("summary"))
}

/// Asks `read` until it answers `true`.
async fn until(what: &str, read: impl AsyncFn() -> bool) {
    for _ in 0..200 {
        if read().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("never: {what}");
}

impl Rig {
    /// The procedure `pr`, `who` subscribed to `kinds`, and the notifier running from now on.
    async fn announcing(&self, subscribers: &[(&str, &[&str])]) {
        self.quiet(subscribers).await;
        self.announce();
    }

    /// Runs the notifier from where [`Self::quiet`] put its cursor.
    fn announce(&self) {
        tokio::spawn(notifier::run(self.state.clone()));
    }

    /// The same, with the notifier still to be started: it will find a backlog.
    async fn quiet(&self, subscribers: &[(&str, &[&str])]) {
        let path = "/projects/uwb/procedures";
        self.call(ORCH, "defineProcedure", path, Some(pr()), 200)
            .await;
        for (who, kinds) in subscribers {
            let body = json!({ "notices": kinds });
            self.call(who, "subscribe", "/subscriptions", Some(body), 200)
                .await;
        }
        let cursor = self.dir.path().join("cursor");
        notifier::write_cursor(&cursor, Versionstamp::at(Timestamp::now()).unwrap()).unwrap();
    }

    async fn follow(&self, title: &str) {
        let task = json!({"project": "uwb", "title": title, "procedure": "pr",
            "evidence": {"issue": 9}});
        self.call(ORCH, "createTask", "/tasks", Some(task), 201)
            .await;
    }

    async fn inbox(&self, who: &str) -> Vec<String> {
        let inbox = self
            .call(who, "listInbox", "/inbox?after=0", None, 200)
            .await;
        inbox["notices"]
            .as_array()
            .unwrap()
            .iter()
            .map(line)
            .collect()
    }

    /// Waits for `last` in `who`'s inbox. The notifier writes in the order of the commits, so
    /// everything it says of an earlier one is written by then.
    async fn told(&self, who: &str, last: &str) {
        let what = format!("{who} is told {last:?}");
        until(&what, async || {
            self.inbox(who).await.iter().any(|l| l == last)
        })
        .await;
    }

    /// Waits until subscribers to `ready`, which `mac:orch` is, were told `times` times that
    /// `task` is. It is only said of a task that is ready when the notifier reads the event,
    /// so whoever would claim it waits for this first.
    async fn ready(&self, task: &str, times: usize) {
        let ready = format!("ready: {task}: ready");
        let what = format!("{task} is ready {times} times");
        until(&what, async || {
            let told = self.inbox(ORCH).await;
            told.iter().filter(|line| **line == ready).count() == times
        })
        .await;
    }

    /// Claims `task` once it was said to be ready.
    async fn take(&self, who: &str, task: &str) -> Value {
        self.ready(task, 1).await;
        self.claim(who, task).await
    }

    async fn built(&self, task: &str, head: &str, token: Option<&Value>) {
        let mut body = json!({"outcome": "pass", "evidence": {"head": head}, "report": "built"});
        match token {
            Some(token) => body["token"] = token.clone(),
            None => body["force"] = json!(true),
        }
        self.report(WORKER, task, "build", body, 200).await;
    }

    async fn green(&self, task: &str, head: &str) {
        let body = json!({"outcome": "pass", "evidence": {"head": head}});
        self.report(ORCH, task, "ci", body, 200).await;
    }

    /// The level and the detail of the doctor's `reporters` check.
    async fn reporters(&self) -> (String, String) {
        let report = self.call(ORCH, "doctor", "/doctor", None, 200).await;
        let checks = report["checks"].as_array().unwrap().iter();
        let mut of = checks.filter(|check| check["check"] == json!("reporters"));
        let check = of.next().unwrap();
        let text = |key: &str| check[key].as_str().unwrap().to_owned();
        (text("level"), text("detail"))
    }

    async fn raise(&self, task: &str, question: &str, to: &str) {
        let path = format!("/tasks/{task}/decisions");
        let body = json!({"question": question, "to": to});
        self.call(WORKER, "raiseDecision", &path, Some(body), 200)
            .await;
    }

    async fn answer(&self, who: &str, decision: &str, body: Value) {
        let path = format!("/tasks/{decision}");
        self.call(who, "answerDecision", &path, Some(body), 200)
            .await;
    }
}

/// One run from its claim to its close, sent back once: every notice of it, to whom, once and
/// in order. The auditor holds its audit throughout, and its own passing verdict, which ends
/// the audit's round, isn't told to it as the run going back.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_tells_its_subscribers_its_holder_and_who_decides_once_each() {
    let Some(rig) = rig().await else {
        return;
    };
    let person: &[&str] = &["decision"];
    rig.announcing(&[(ORCH, &["step", "ready"]), (PERSON, person)])
        .await;
    rig.follow("Fix it").await;
    let working = rig.take(WORKER, "uwb-1").await;
    rig.built("uwb-1", HEAD, Some(&working)).await;
    let red = json!({"outcome": "fail", "reason": "clippy\nfails"});
    rig.report(ORCH, "uwb-1", "ci", red, 200).await;
    rig.built("uwb-1", HEAD_2, Some(&working)).await;
    rig.raise("uwb-1", "Ship it?", "person").await;
    rig.raise("uwb-1", "Squash?", ORCH).await;
    rig.raise("uwb-1", "Rename?", "person").await;
    rig.answer(PERSON, "uwb-1/decisions/3", json!({"answer": "no"}))
        .await;
    rig.green("uwb-1", HEAD_2).await;
    let auditing = rig.take(AUDITOR, "uwb-2").await;
    let verdict = json!({"outcome": "pass", "evidence": {"head": HEAD_2}, "token": auditing});
    rig.report(AUDITOR, "uwb-1", "audit", verdict, 200).await;
    rig.answer(ORCH, "uwb-1/decisions/2", json!({"answer": "no"}))
        .await;
    rig.answer(PERSON, "uwb-1/decisions/1", json!({"answer": "yes"}))
        .await;
    let merged = json!({"outcome": "pass", "evidence": {"head": HEAD_2}});
    rig.report(ORCH, "uwb-1", "merge", merged, 200).await;

    let done = "step: uwb-1 pr: merge → done (head 2222222)";
    rig.told(ORCH, done).await;
    assert_eq!(
        rig.inbox(ORCH).await,
        [
            "ready: uwb-1: ready",
            "step: uwb-1 pr: build → ci (head 1111111)",
            "step: uwb-1 pr: ci failed → build (head 1111111): clippy fails",
            "step: uwb-1 pr: build → ci (head 2222222)",
            "decision: uwb-1: decision 2: Squash?",
            "ready: uwb-2: ready",
            "step: uwb-1 pr: ci → audit (head 2222222)",
            "step: uwb-1 pr: audit → decisions (head 2222222)",
            "step: uwb-1 pr: decisions → merge (head 2222222)",
            done,
        ]
    );
    assert_eq!(
        rig.inbox(WORKER).await,
        [
            "sent_back: uwb-1: sent back to build (round 2): clippy fails",
            "answered: uwb-1: decision 3 answered: no",
            "step: uwb-1 pr: ci → audit (head 2222222)",
            "answered: uwb-1: decision 2 answered: no",
            "answered: uwb-1: decision 1 answered: yes",
            "taken_back: uwb-1: the claim was taken back",
        ]
    );
    assert_eq!(
        rig.inbox(PERSON).await,
        [
            "decision: uwb-1: decision 1: Ship it?",
            "decision: uwb-1: decision 3: Rename?",
            "decision: uwb-1: decision 1 holds the run at decisions",
        ]
    );
    assert_eq!(rig.show("uwb-2").await["status"], json!("in_progress"));
    assert_eq!(rig.inbox(AUDITOR).await, [""; 0]);
}

/// A run that nobody holds and that goes back to its `work` step makes its task ready again,
/// and whatever else voids an audit's round tells the audit's holder why.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_sent_back_is_ready_again_and_a_voided_audit_tells_its_holder() {
    let Some(rig) = rig().await else {
        return;
    };
    rig.announcing(&[(ORCH, &["ready"])]).await;
    rig.follow("Fix it").await;
    rig.ready("uwb-1", 1).await;
    rig.built("uwb-1", HEAD, None).await;
    rig.green("uwb-1", HEAD).await;
    rig.take("mac:a1", "uwb-2").await;
    let head = json!({"outcome": "head", "evidence": {"head": HEAD_2}});
    rig.report(ORCH, "uwb-1", "audit", head, 200).await;
    let red = json!({"outcome": "fail", "reason": "red"});
    rig.report(ORCH, "uwb-1", "ci", red, 200).await;
    rig.ready("uwb-1", 2).await;
    rig.built("uwb-1", HEAD_2, None).await;
    rig.green("uwb-1", HEAD_2).await;
    rig.take("mac:a2", "uwb-3").await;
    let retry = json!({"outcome": "retry"});
    rig.report(ORCH, "uwb-1", "audit", retry, 200).await;
    rig.take("mac:a3", "uwb-4").await;
    let detach = json!({"reason": "by hand"});
    let path = "/tasks/uwb-1/procedure/detach";
    rig.call(ORCH, "detachProcedure", path, Some(detach), 200)
        .await;

    // Sent back by an answer, with the audit's holder's verdict behind it, and then abandoned.
    rig.follow("Again").await;
    let working = rig.take(WORKER, "uwb-5").await;
    rig.built("uwb-5", HEAD, Some(&working)).await;
    rig.green("uwb-5", HEAD).await;
    let auditing = rig.take("mac:a4", "uwb-6").await;
    rig.raise("uwb-5", "Ship it?", "person").await;
    let verdict = json!({"outcome": "pass", "evidence": {"head": HEAD}, "token": auditing});
    rig.report("mac:a4", "uwb-5", "audit", verdict, 200).await;
    let back = json!({"answer": "rename it", "send_back": true});
    rig.answer(PERSON, "uwb-5/decisions/1", back).await;
    rig.built("uwb-5", HEAD, Some(&working)).await;
    rig.green("uwb-5", HEAD).await;
    rig.take("mac:a5", "uwb-7").await;
    let close = json!({"outcome": "wontfix", "token": working});
    rig.call(WORKER, "closeTask", "/tasks/uwb-5/close", Some(close), 200)
        .await;

    let abandoned = "sent_back: uwb-7: its round is void (audit round 2 of uwb-5): \
                     the run was abandoned";
    rig.told("mac:a5", abandoned).await;
    assert_eq!(rig.inbox("mac:a5").await, [abandoned]);
    for (who, line) in [
        (
            "mac:a1",
            "uwb-2: its round is void (audit round 1 of uwb-1): new head 2222222",
        ),
        (
            "mac:a2",
            "uwb-3: its round is void (audit round 2 of uwb-1): the step was retried",
        ),
        (
            "mac:a3",
            "uwb-4: its round is void (audit round 3 of uwb-1): by hand",
        ),
    ] {
        assert_eq!(
            rig.inbox(who).await,
            [format!("sent_back: {line}")],
            "{who}"
        );
    }
    assert_eq!(rig.inbox("mac:a4").await, [""; 0], "its verdict passed");
    assert_eq!(
        rig.inbox(WORKER).await,
        [
            "step: uwb-5 pr: ci → audit (head 1111111)",
            "answered: uwb-5: decision 1 answered, and the run sent back: rename it",
            "sent_back: uwb-5: sent back to build (round 2): rename it",
            "step: uwb-5 pr: ci → audit (head 1111111)",
        ]
    );
    // uwb-1 once when it was made and once when it was sent back, held by nobody; uwb-5, which
    // was held, only when it was made.
    let ready = [
        "uwb-1", "uwb-2", "uwb-1", "uwb-3", "uwb-4", "uwb-5", "uwb-6", "uwb-7",
    ];
    let ready = ready.map(|task| format!("ready: {task}: ready"));
    assert_eq!(rig.inbox(ORCH).await, ready);
}

/// A failure that leads to a `decision` step goes on from there by itself, in the same commit:
/// the holder is told where that left the run, with the failure's reason.
#[tokio::test(flavor = "multi_thread")]
async fn a_failure_through_a_decision_step_sends_the_holder_back_to_work() {
    let Some(rig) = rig().await else {
        return;
    };
    rig.announcing(&[(ORCH, &["ready"])]).await;
    let asks = json!({"name": "asks", "step": [
        {"name": "ask", "kind": "decision", "next": "build"},
        {"name": "build", "kind": "work", "next": "ci"},
        {"name": "ci", "kind": "check", "by": "anyone", "on_fail": "ask"}]});
    let path = "/projects/uwb/procedures";
    rig.call(ORCH, "defineProcedure", path, Some(asks), 200)
        .await;
    let task = json!({"project": "uwb", "title": "Fix it", "procedure": "asks"});
    rig.call(ORCH, "createTask", "/tasks", Some(task), 201)
        .await;
    let working = rig.take(WORKER, "uwb-1").await;
    let built = json!({"outcome": "pass", "report": "built", "token": working});
    rig.report(WORKER, "uwb-1", "build", built, 200).await;
    let red = json!({"outcome": "fail", "reason": "red"});
    rig.report(ORCH, "uwb-1", "ci", red, 200).await;
    let back = "sent_back: uwb-1: sent back to build (round 2): red";
    rig.told(WORKER, back).await;
    assert_eq!(rig.inbox(WORKER).await, [back]);
}

/// A run sent back that waits at a `decision` step: the answer that lets it on to its `work`
/// step tells the holder why it is back there, or says the task is ready if nobody holds it. A
/// later `work` step the run comes to is ready too; who holds the task hears only that the check
/// before it passed.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_waited_on_an_answer_tells_who_is_to_work_again() {
    let Some(rig) = rig().await else {
        return;
    };
    rig.announcing(&[(ORCH, &["ready"])]).await;
    let asks = json!({"name": "asks", "step": [
        {"name": "ask", "kind": "decision", "next": "build"},
        {"name": "build", "kind": "work", "next": "ci"},
        {"name": "ci", "kind": "check", "by": "anyone", "next": "polish", "on_fail": "ask"},
        {"name": "polish", "kind": "work", "next": "final"},
        {"name": "final", "kind": "decision"}]});
    let path = "/projects/uwb/procedures";
    rig.call(ORCH, "defineProcedure", path, Some(asks), 200)
        .await;
    for title in ["held", "free"] {
        let task = json!({"project": "uwb", "title": title, "procedure": "asks"});
        rig.call(ORCH, "createTask", "/tasks", Some(task), 201)
            .await;
    }
    let working = rig.take(WORKER, "uwb-1").await;
    rig.ready("uwb-2", 1).await;
    let mut held = json!({"outcome": "pass", "report": "built"});
    let mut free = held.clone();
    held["token"] = working;
    free["force"] = json!(true);
    let green = json!({"outcome": "pass"});
    for (task, built) in [("uwb-1", held), ("uwb-2", free)] {
        rig.report(WORKER, task, "build", built.clone(), 200).await;
        rig.raise(task, "How?", "person").await;
        let red = json!({"outcome": "fail", "reason": "red"});
        rig.report(ORCH, task, "ci", red, 200).await;
        let answer = format!("{task}/decisions/1");
        rig.answer(PERSON, &answer, json!({"answer": "so"})).await;
        if task == "uwb-2" {
            rig.ready(task, 2).await;
        }
        rig.report(WORKER, task, "build", built, 200).await;
        rig.report(ORCH, task, "ci", green.clone(), 200).await;
    }
    rig.ready("uwb-2", 3).await;
    rig.ready("uwb-1", 1).await;
    assert_eq!(
        rig.inbox(WORKER).await,
        [
            "answered: uwb-1: decision 1 answered: so",
            "sent_back: uwb-1: sent back to build (round 2): red",
            "step: uwb-1 asks: ci → polish",
            "answered: uwb-2: decision 1 answered: so",
        ]
    );
}

/// A notifier that comes to a run whose history is more than one reply may hold still says all
/// of it, and to whom it concerned then: the worker that was sent back, not the one that holds
/// the task by now. Each pass's event holds two reports of 1 MiB, and a reply 8 MiB.
#[tokio::test(flavor = "multi_thread")]
async fn a_history_past_the_reply_limit_is_told_to_who_held_the_task_then() {
    let Some(rig) = rig_on("", Some(8 << 20)).await else {
        return;
    };
    rig.quiet(&[]).await;
    rig.follow("Fix it").await;
    let working = rig.claim(WORKER, "uwb-1").await;
    let mut told = Vec::new();
    for round in 1..=6 {
        let report = format!("{round}").repeat(1 << 20);
        let built = json!({"outcome": "pass", "evidence": {"head": HEAD}, "report": report,
            "token": working});
        rig.report(WORKER, "uwb-1", "build", built, 200).await;
        let red = json!({"outcome": "fail", "reason": format!("red {round}")});
        rig.report(ORCH, "uwb-1", "ci", red, 200).await;
        let round = round + 1;
        let line = format!("sent back to build (round {round}): red {}", round - 1);
        told.push(format!("sent_back: uwb-1: {line}"));
    }
    let release = json!({"token": working});
    rig.call(
        WORKER,
        "releaseTask",
        "/tasks/uwb-1/release",
        Some(release),
        200,
    )
    .await;
    rig.claim("mac:late", "uwb-1").await;
    rig.raise("uwb-1", "Is this all?", "mac:late").await;
    rig.announce();
    let last = "decision: uwb-1: decision 1: Is this all?";
    rig.told("mac:late", last).await;
    assert_eq!(rig.inbox("mac:late").await, [last]);
    assert_eq!(rig.inbox(WORKER).await, told);
}

/// `reporters` warns while a run has waited over 15 minutes at a step that names `checks` and no
/// listed reporter was seen in that time. A step that names none, a run at another step and a
/// reporter that asked for anything since are all quiet.
#[tokio::test(flavor = "multi_thread")]
async fn the_doctor_warns_of_a_run_that_waits_with_no_reporter_seen() {
    let Some(rig) = rig_with("health.reporters = [\"mac:ci-reporter\"]\n").await else {
        return;
    };
    let found = async || rig.reporters().await;
    let quiet = "no run has waited over 15 min at a step that names checks";
    let quiet = ("ok".to_owned(), quiet.to_owned());
    rig.quiet(&[]).await;
    let mut plain = pr();
    plain["name"] = json!("plain");
    plain["step"][1].as_object_mut().unwrap().remove("checks");
    let path = "/projects/uwb/procedures";
    rig.call(ORCH, "defineProcedure", path, Some(plain), 200)
        .await;
    let task = json!({"project": "uwb", "title": "Plain", "procedure": "plain",
        "evidence": {"issue": 9}});
    rig.call(ORCH, "createTask", "/tasks", Some(task), 201)
        .await;
    rig.built("uwb-1", HEAD, None).await;
    rig.follow("Fix it").await;
    rig.ahead.store(20, Ordering::Relaxed);
    assert_eq!(found().await, quiet, "no waiting run's step names checks");
    rig.built("uwb-2", HEAD, None).await;
    rig.ahead.store(34, Ordering::Relaxed);
    assert_eq!(found().await, quiet, "it has waited 14 minutes");

    let waits = "1 run has waited over 15 min for checks (up to 10 shown): uwb-2 at ci";
    rig.ahead.store(36, Ordering::Relaxed);
    let never = format!("mac:ci-reporter never seen, or not for 30 days; {waits}");
    assert_eq!(found().await, ("warn".to_owned(), never));
    rig.call("mac:ci-reporter", "listRuns", "/runs", None, 200)
        .await;
    let seen = format!("mac:ci-reporter last seen 0 min ago; {waits}");
    until("the reporter is seen", async || {
        found().await == ("ok".to_owned(), seen.clone())
    })
    .await;
    rig.ahead.store(52, Ordering::Relaxed);
    let gone = format!("mac:ci-reporter last seen 16 min ago; {waits}");
    assert_eq!(found().await, ("warn".to_owned(), gone));
    rig.green("uwb-2", HEAD).await;
    assert_eq!(found().await, quiet, "it went on to a step without checks");
}

/// `reporters` reads the version each run pinned: a later one that names no checks doesn't quiet
/// a run that waits for them, nor does an earlier one that names some speak for a later run.
#[tokio::test(flavor = "multi_thread")]
async fn the_doctor_judges_a_waiting_run_by_the_version_it_pinned() {
    let Some(rig) = rig_with("health.reporters = [\"mac:ci-reporter\"]\n").await else {
        return;
    };
    rig.quiet(&[]).await;
    rig.follow("On version 1").await;
    rig.built("uwb-1", HEAD, None).await;
    let mut second = pr();
    second["step"][1].as_object_mut().unwrap().remove("checks");
    let path = "/projects/uwb/procedures";
    let defined = rig
        .call(ORCH, "defineProcedure", path, Some(second), 200)
        .await;
    assert_eq!(defined["version"], json!(2));
    rig.follow("On version 2").await;
    rig.built("uwb-2", HEAD, None).await;
    rig.ahead.store(16, Ordering::Relaxed);
    let only = "mac:ci-reporter never seen, or not for 30 days; \
                1 run has waited over 15 min for checks (up to 10 shown): uwb-1 at ci";
    assert_eq!(rig.reporters().await, ("warn".to_owned(), only.to_owned()));
}

/// A webhook that takes only urgent notices gets a decision and a breach, and no other step.
/// The breach's first push is refused: the retry reads its urgency from its event again.
#[tokio::test(flavor = "multi_thread")]
async fn a_webhook_for_urgent_notices_gets_decisions_and_breaches() {
    let (phone, url) = Phone::new().await;
    let hook = format!(
        "push.webhook.phone.url = \"{url}\"\npush.webhook.phone.secret = \"{}\"\n\
         push.webhook.phone.min_urgency = \"urgent\"\n",
        "s".repeat(32)
    );
    let Some(rig) = rig_with(&hook).await else {
        return;
    };
    let wait = jiff::SignedDuration::from_millis(100);
    let schedule = musterd::config::RetrySchedule::new(wait, &[wait, wait, wait]).unwrap();
    rig.state.notices().set_retry(schedule);
    let target = json!({"target": "webhook:phone"});
    rig.call(PERSON, "setPush", "/push", Some(target), 200)
        .await;
    rig.announcing(&[(PERSON, &["step", "decision"])]).await;
    rig.follow("Fix it").await;
    rig.built("uwb-1", HEAD, None).await;
    rig.raise("uwb-1", "Ship it?", "person").await;
    rig.green("uwb-1", HEAD).await;
    let decision = "decision: uwb-1: decision 1: Ship it?";
    until("the decision is pushed", async || {
        phone.lines() == [decision]
    })
    .await;
    rig.told(PERSON, "step: uwb-1 pr: ci → audit (head 1111111)")
        .await;
    phone.refused.store(1, Ordering::SeqCst);
    // Merged while the audit was still to come.
    let merged = json!({"outcome": "pass", "evidence": {"head": HEAD}});
    rig.report(ORCH, "uwb-1", "merge", merged, 200).await;
    let breach = "step: uwb-1 pr: breached at audit (head 1111111)";
    until("the breach is pushed", async || {
        phone.lines() == [decision, breach]
    })
    .await;
    assert_eq!(phone.refused.load(Ordering::SeqCst), 0, "refused once");
    assert_eq!(rig.inbox(PERSON).await.len(), 4);
}

/// `GET /v1/stream` tells that a note from outside was written and by whom, and gives none of its
/// text, not to a person either: of the ways out of `musterd` it is the one that goes round the
/// notes' own answers.
#[tokio::test(flavor = "multi_thread")]
async fn the_stream_gives_nothing_of_what_strangers_wrote() {
    const WORD: &str = "zebrafinch";
    let Some(rig) = rig().await else { return };
    let task = json!({"project": "uwb", "title": "Work"});
    rig.call(ORCH, "createTask", "/tasks", Some(task), 201)
        .await;
    for (kind, body) in [("outside", WORD), ("comment", "keep the flag")] {
        let note = json!({"kind": kind, "body": body, "source": format!("{kind}-{WORD}")});
        let path = "/tasks/uwb-1/notes";
        rig.call(ORCH, "addNote", path, Some(note), 201).await;
    }
    for who in [WORKER, PERSON] {
        let text = rig.stream_until(who, "\"kind\":\"comment\"").await;
        assert!(!text.contains(WORD), "{who}: {text}");
        let told: Vec<Value> = text
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["entry"].take())
            .filter(|entry| entry["verb"] == "note_added")
            .map(|entry| entry["after"].clone())
            .collect();
        let after = |kind: &str| json!({"kind": kind, "author": ORCH});
        assert_eq!(told, [after("outside"), after("comment")], "{text}");
    }
}

/// The largest definition `define` takes comes back from its own export: with the longest names,
/// and with every default left out that the export writes, at each of the most steps.
#[tokio::test(flavor = "multi_thread")]
async fn the_largest_definition_define_takes_can_be_imported_back() {
    // A request's body, but an import's (docs/cli-and-api.md, "The HTTP API").
    const MAX_BODY: usize = 4 << 20;
    let (Some(rig), Some(copy)) = (rig().await, rig().await) else {
        return;
    };
    let key = "u".repeat(16);
    let project = json!({"key": key, "name": "U"});
    rig.call(ORCH, "addProject", "/projects", Some(project), 201)
        .await;
    let name = |n: usize| format!("{n:0>64}");
    let steps: Vec<Value> = (1..=16)
        .map(|n| {
            let mut step = json!({"name": name(n), "kind": "task",
                                  "task": {"title": "Audit", "body": ""}});
            if n < 16 {
                step["next"] = json!(name(n + 1));
            }
            step
        })
        .collect();
    let define = async |padding: usize| {
        let body = json!({"name": name(0), "description": "x".repeat(padding), "step": steps});
        let body = Some(("application/json", body.to_string()));
        let path = format!("/projects/{key}/procedures");
        let author = format!("mac:{}", "a".repeat(48));
        rig.send(&author, None, &path, body).await.0
    };
    let bare = json!({"name": name(0), "description": "", "step": steps});
    let room = MAX_BODY - bare.to_string().len();
    assert_eq!(define(room + 1).await, 413);
    assert_eq!(define(room).await, 200);

    let export = async |rig: &Rig| {
        let path = format!("/export?procedures=true&project={key}");
        let (status, file) = rig.send(ORCH, None, &path, None).await;
        assert_eq!(status, 200);
        String::from_utf8(file).unwrap()
    };
    let file = export(&rig).await;
    let line = file.lines().nth(1).unwrap();
    assert!(line.len() > MAX_BODY + 900, "{}", line.len());
    let body = Some(("application/x-ndjson", file.clone()));
    let (status, report) = copy.send(ORCH, None, "/import", body).await;
    let report = String::from_utf8(report).unwrap();
    assert_eq!(status, 200, "{report}");
    assert!(report.contains("\"procedures\":1"), "{report}");
    // Not `assert_eq!`, which would print 8 MiB.
    let same = export(&copy).await.lines().nth(1) == Some(line);
    assert!(same, "the copy's line differs");
}
