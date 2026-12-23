//! The procedure and decision operations through `musterd`'s routes on the real store, against a
//! throwaway SurrealDB 4.0.1 (docs/procedures.md). Each answer is validated against the schema
//! `openapi.yaml` gives its operation: `tests/contract.rs` can't, since it runs over `MemStore`,
//! which keeps no runs. Skipped without a `surreal` binary unless `MUSTER_REQUIRE_SURREAL=1`.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, header};
use http_body_util::BodyExt as _;
use jiff::Timestamp;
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
    ConnectOptions::new(
        format!("ws://{}", server.address()),
        NAMESPACE,
        DATABASE,
        Credentials::Database {
            username: login.username.clone(),
            password: Password::new(login.password.clone()),
        },
    )
}

/// `musterd`'s routes on a migrated scratch server, with the document they are checked against.
struct Rig {
    server: ScratchServer,
    dir: tempfile::TempDir,
    app: Router,
    state: AppState<SurrealStore>,
    spec: Value,
}

/// `None` to skip.
async fn rig() -> Option<Rig> {
    rig_with("").await
}

/// The same, with `extra` lines at the top of `musterd`'s config; `{dir}` in them is the
/// rig's temporary directory.
async fn rig_with(extra: &str) -> Option<Rig> {
    let server = ScratchServer::start_or_skip(Storage::Memory).await?;
    let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    let backoff = Backoff {
        first: Duration::from_millis(50),
        max: Duration::from_millis(200),
    };
    let store = start_store(as_user(&server, server.musterd().unwrap()), backoff)
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let extra = extra.replace("{dir}", &dir.path().display().to_string());
    let text = format!(
        "{extra}bind = \"127.0.0.1:7070\"\nallowed_peers = [\"alans-macbook-pro\"]\n\
         machine_tokens = \"{}\"\ndatabase_url = \"ws://{}\"\ndatabase_user = \"musterd\"\n\
         notifier_cursor = \"{}\"\nnotifier_batch = \"PT0.01S\"\n",
        dir.path().join("machine-tokens.toml").display(),
        server.address(),
        dir.path().join("cursor").display(),
    );
    let config = Config::parse(&text, Path::new("musterd.toml"), None).unwrap();
    let peers = FixedPeers::new().with(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        "alans-macbook-pro",
        Some(UserId(1001)),
    );
    let tokens = MachineTokens::new([("mac".parse().unwrap(), TokenHash::of("mac-token"))]);
    let auth = Arc::new(Auth::for_config(peers, &config, Arc::new(tokens)));
    let state = AppState::new(Arc::new(store), config);
    let app = router(state.clone(), auth);
    let spec = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../openapi.yaml");
    let spec = yaml_serde::from_str(&std::fs::read_to_string(spec).unwrap()).unwrap();
    let rig = Rig {
        server,
        dir,
        app,
        state,
        spec,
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
        static KEYS: AtomicU32 = AtomicU32::new(0);
        let method = if body.is_some() { "POST" } else { "GET" };
        let mut request = Request::builder()
            .method(method)
            .uri(format!("/v1{path}"))
            .header(header::AUTHORIZATION, "Bearer mac-token")
            .header("muster-agent", who)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(launcher) = launcher {
            request = request.header("muster-agent-launcher", launcher);
        }
        if body.is_some() {
            let key = KEYS.fetch_add(1, Ordering::Relaxed);
            request = request.header("idempotency-key", format!("\"p-{key}\""));
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        let mut request = request.body(body).unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, 40000))));
        let response = self.app.clone().oneshot(request).await.unwrap();
        let got = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let answer: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        assert_eq!(got.as_u16(), status, "{operation} {path}: {answer}");
        if got.is_success() {
            self.validate(operation, status, &answer);
        }
        answer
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
             "next": "audit", "on_fail": "build"},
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
