//! The living roadmap's routes before the slices that build them (docs/living-roadmap.md,
//! "Building it"): what can be asked is read whole and refused, never quietly left undone.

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

#[tokio::test]
async fn the_roadmap_operations_read_their_request_and_say_they_arent_built() {
    let app = App::new();
    app.project().await;
    let path = "/projects/uwb/roadmap";
    let read = Req::get(&format!("{path}?under=uwb-1&closed=true"));
    let detail = refused(&app, read, ExitCode::Unreachable).await;
    assert!(detail.contains("isn't built yet"), "{detail}");
    let change = |change: Value| {
        let body = json!({"reason": "why", "dry_run": true, "changes": [change]});
        Req::write(Method::Post, path, &body).key(&app.fresh_key())
    };
    let good = json!({"change": "place", "task": "uwb-1", "under": "uwb-2"});
    refused(&app, change(good), ExitCode::Unreachable).await;
    let nowhere = json!({"change": "place", "task": "uwb-1"});
    let detail = refused(&app, change(nowhere), ExitCode::BadInput).await;
    assert!(detail.contains("one of under"), "{detail}");
    let blank = json!({"reason": " ", "changes": []});
    let blank = Req::write(Method::Post, path, &blank).key(&app.fresh_key());
    let detail = refused(&app, blank, ExitCode::BadInput).await;
    assert!(detail.contains("reason"), "{detail}");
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
