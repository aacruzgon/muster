//! The living roadmap's routes (docs/living-roadmap.md), and what a later slice builds, which is
//! refused and never quietly left undone.

use axum::http::StatusCode;
use muster_api::Method;
use muster_core::{Adopt, ExitCode, PlanReason, RoadmapChange, RoadmapRequest, RootEpic, Title};
use muster_store::{RoadmapWrite, Store, WriteContext};
use serde_json::{Value, json};

use super::{App, Req, id};

/// The problem `req` is answered with, which has this exit code.
async fn refused(app: &App, req: Req, code: ExitCode) -> String {
    let reply = app.send(req).await;
    reply.expect_problem(code);
    reply.problem_detail().unwrap()
}

#[tokio::test]
async fn a_parameter_of_a_later_slice_is_bad_input() {
    let app = App::new();
    app.project().await;
    let write =
        |path: &str, body: Value| Req::write(Method::Post, path, &body).key(&app.fresh_key());
    for (req, want) in [
        (Req::get("/ready?project=uwb&by=roadmap"), "slice 4"),
        (Req::get("/ready?project=uwb&by=age"), "by"),
        (
            write("/claims", json!({"project": "uwb", "by": "roadmap"})),
            "slice 4",
        ),
        (
            Req::get("/projects/uwb/roadmap?at=2026-12-01T00:00:00Z"),
            "slice 7",
        ),
        (
            Req::get("/projects/uwb/roadmap?since=2026-12-01T00:00:00Z"),
            "slice 7",
        ),
        (
            Req::get("/projects/uwb/roadmap?summary=true&closed=true"),
            "summary",
        ),
        (Req::get("/projects/uwb/roadmap?depth=2"), "depth"),
        (
            write(
                "/subscriptions",
                json!({"project": "uwb", "notices": ["plan"]}),
            ),
            "slice 5",
        ),
        (
            write(
                "/subscriptions",
                json!({"project": "uwb", "notices": ["plan"], "add": true}),
            ),
            "slice 5",
        ),
    ] {
        let detail = refused(&app, req, ExitCode::BadInput).await;
        assert!(detail.contains(want), "{want}: {detail}");
    }
    let subscriptions = app.get("/subscriptions").await.json();
    assert_eq!(subscriptions["subscriptions"], json!([]));
}

/// Creates a task of `uwb` and gives its id.
async fn create(app: &App, title: &str, kind: &str, parent: Option<&str>) -> String {
    let mut body = json!({"project": "uwb", "title": title, "kind": kind});
    if let Some(parent) = parent {
        body["parent"] = json!(parent);
    }
    let req = Req::write(Method::Post, "/tasks", &body).key(&app.fresh_key());
    let made = app.send(req).await;
    made.expect(StatusCode::CREATED);
    made.json()["id"].as_str().unwrap().to_owned()
}

fn changing(app: &App, dry_run: bool, changes: Value) -> Req {
    let body = json!({"reason": "why", "dry_run": dry_run, "changes": changes});
    Req::write(Method::Post, "/projects/uwb/roadmap", &body).key(&app.fresh_key())
}

#[tokio::test]
async fn a_roadmap_is_started_changed_and_read() {
    let app = App::new();
    app.project().await;
    let path = "/projects/uwb/roadmap";
    let phase = create(&app, "Phase 1", "epic", None).await;
    let task = create(&app, "Ranging", "task", Some(&phase)).await;
    let none = app.get(path).await.json();
    assert_eq!((none.get("root"), &none["open"]), (None, &json!(1)));

    let init = json!([{"change": "root", "title": "UWB", "adopt_all": true}]);
    let dry = app.send(changing(&app, true, init.clone())).await;
    dry.expect(StatusCode::OK);
    assert_eq!(app.get(path).await.json().get("root"), None);
    let done = app.send(changing(&app, false, init)).await;
    done.expect(StatusCode::OK);
    let (dry, done) = (dry.json(), done.json());
    assert_eq!(
        (&dry["dry_run"], &done["dry_run"]),
        (&json!(true), &json!(false))
    );
    for field in ["root", "moved", "gated", "standing", "links", "closed"] {
        assert_eq!(dry[field], done[field], "{field}");
    }
    assert_eq!(done["root"]["id"], "uwb-3");
    assert_eq!(done["gated"][0]["id"], json!(phase));

    let plan = app.get(path).await.json();
    assert_eq!(plan["root"], json!({"id": "uwb-3", "title": "UWB"}));
    assert_eq!(plan["current"]["id"], json!(phase));
    let nodes = plan["nodes"].as_array().unwrap().iter();
    let ids: Vec<&Value> = nodes.map(|n| &n["id"]).collect();
    assert_eq!(ids, [&json!(phase), &json!(task)]);
    let part = app.get(&format!("{path}?under={task}")).await.json();
    assert_eq!(part["nodes"].as_array().unwrap().len(), 1);
    let summary = app.get(&format!("{path}?summary=true")).await.json();
    assert_eq!((summary.get("nodes"), &summary["gates"]), (None, &json!(1)));
    let shown = app.get(&format!("/tasks/{task}")).await.json();
    assert_eq!(shown["place"]["path"][0]["id"], json!(phase));
}

/// Each refusal has the exit code the rest of `/v1` gives it, and writes nothing.
#[tokio::test]
async fn a_change_that_is_refused_says_why_with_its_exit_code() {
    let app = App::new();
    app.project().await;
    let epic = create(&app, "Phase 1", "epic", None).await;
    let task = create(&app, "Ranging", "task", None).await;
    let place = json!([{"change": "place", "task": task, "under": epic}]);
    let missing = json!([{"change": "place", "task": "uwb-99", "under": epic}]);
    let under_itself = json!([{"change": "place", "task": epic, "under": epic}]);
    let nowhere = json!([{"change": "place", "task": task}]);
    for (changes, code, told) in [
        (missing, ExitCode::NotFound, "uwb-99"),
        (under_itself, ExitCode::BadInput, "cycle"),
        (nowhere, ExitCode::BadInput, "one of under"),
        (json!([]), ExitCode::BadInput, "no change"),
    ] {
        let detail = refused(&app, changing(&app, false, changes), code).await;
        assert!(detail.contains(told), "{told}: {detail}");
    }
    let blank = json!({"reason": " ", "changes": []});
    let blank = Req::write(Method::Post, "/projects/uwb/roadmap", &blank);
    let detail = refused(&app, blank.key(&app.fresh_key()), ExitCode::BadInput).await;
    assert!(detail.contains("reason"), "{detail}");
    let nobodys = Req::get("/projects/nope/roadmap");
    refused(&app, nobodys, ExitCode::NotFound).await;
    let unplaced = format!("/projects/uwb/roadmap?under={task}");
    let detail = refused(&app, Req::get(&unplaced), ExitCode::BadInput).await;
    assert!(
        detail.contains("isn't in the project's roadmap"),
        "{detail}"
    );

    // A worker's, by the launcher it names, a dry run too; the orchestrator's names none.
    for dry_run in [true, false] {
        let req = changing(&app, dry_run, place.clone());
        let req = req.header("muster-agent-launcher", "rex-agent");
        let detail = refused(&app, req, ExitCode::BadInput).await;
        assert!(detail.contains("rex-agent"), "{detail}");
    }
    let rev = app.get(&format!("/tasks/{task}")).await.json()["task"]["rev"].clone();
    assert_eq!(rev, 1);
    app.send(changing(&app, false, place))
        .await
        .expect(StatusCode::OK);
}

/// An export has the plan, and only an export shows a rank; until slice 2 an import refuses one
/// rather than lose it. A server from before the roadmap does lose it: an import's lines are
/// open views, and a field it doesn't know is passed over.
#[tokio::test]
async fn an_export_carries_the_plan_and_an_import_refuses_it() {
    let app = App::new();
    app.project().await;
    for title in ["Phase 1", "Ranging"] {
        let body = json!({"project": "uwb", "title": title, "kind": "epic"});
        let req = Req::write(Method::Post, "/tasks", &body).key(&app.fresh_key());
        app.send(req).await.expect(StatusCode::CREATED);
    }
    let write = RoadmapWrite {
        project: "uwb".parse().unwrap(),
        request: RoadmapRequest {
            reason: PlanReason::new("start").unwrap(),
            changes: vec![RoadmapChange::Root {
                epic: RootEpic::New(Title::new("UWB").unwrap()),
                adopt: Adopt::These(vec![id("uwb-1")]),
            }],
        },
        dry_run: false,
        launcher: None,
    };
    let ctx = WriteContext {
        agent: "mac:orch".parse().unwrap(),
        idempotency: "start".parse().unwrap(),
        request_hash: muster_store::RequestHash([1; 32]),
        now: app.clock.now(),
    };
    let respond = |_: &muster_store::RoadmapChanged| muster_store::StoredResponse {
        status: 200,
        content_type: "application/json".into(),
        body: Vec::new(),
    };
    let written = app.store.change_roadmap(&ctx, &write, &respond).await;
    assert!(matches!(written, Ok(muster_store::Written::Fresh(_))));

    let shown = app.get("/tasks/uwb-1").await.json();
    assert_eq!(shown["task"].get("rank"), None);
    assert_eq!(shown["place"]["position"], json!({"at": 1, "of": 1}));
    assert_eq!(app.get("/tasks/uwb-2").await.json().get("place"), None);
    let projects = app.get("/projects").await.json();
    assert_eq!(projects["projects"][0]["roadmap"], "uwb-3");

    let export = app.get("/export").await.text();
    let lines: Vec<Value> = export
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines[0]["roadmap"], "uwb-3");
    assert_eq!(lines[1]["rank"], "i");
    let import = |lines: &[Value]| {
        let file: Vec<String> = lines.iter().map(ToString::to_string).collect();
        Req::new(Method::Post, "/import")
            .key("\"import\"")
            .raw(&file.join("\n"))
            .header("content-type", "application/x-ndjson")
    };
    let other = App::new();
    let mut without_root = lines.clone();
    without_root[0].as_object_mut().unwrap().remove("roadmap");
    for (file, line) in [(&lines, "line 1"), (&without_root, "line 2")] {
        let detail = refused(&other, import(file), ExitCode::BadInput).await;
        assert!(
            detail.contains("slice 2") && detail.contains(line),
            "{detail}"
        );
    }
    // As a server from before it reads the same file: by names it doesn't know.
    let mut unknown = lines;
    for line in &mut unknown {
        let line = line.as_object_mut().unwrap();
        for field in ["roadmap", "rank"] {
            if let Some(value) = line.remove(field) {
                line.insert(format!("{field}_unknown"), value);
            }
        }
    }
    other.send(import(&unknown)).await.expect(StatusCode::OK);
}
