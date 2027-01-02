//! The living roadmap's routes (docs/living-roadmap.md), and what a later slice builds, which is
//! refused and never quietly left undone.

use axum::http::StatusCode;
use jiff::SignedDuration;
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

/// What the comments' next slice builds (docs/ci-events.md): a note whose text has to be
/// withheld isn't taken before it can be, and nothing is written.
#[tokio::test]
async fn what_the_comments_server_slice_builds_is_bad_input() {
    let app = App::new();
    app.project().await;
    let task = app.task("Work").await;
    let token = app.claim("mac:w1", &task).await;
    let write =
        |path: &str, body: Value| Req::write(Method::Post, path, &body).key(&app.fresh_key());
    for req in [
        write(
            "/subscriptions",
            json!({"project": "uwb", "notices": ["comment"]}),
        ),
        write(
            "/subscriptions",
            json!({"project": "uwb", "notices": ["comment"], "add": true}),
        ),
        write(
            &format!("/tasks/{task}/notes"),
            json!({"kind": "outside", "body": "x", "source": "s"}),
        ),
        write(
            &format!("/tasks/{task}/release"),
            json!({"token": token, "note": "x", "note_kind": "outside"}),
        ),
        Req::get(&format!("/tasks/{task}?notes=true&outside=true")),
    ] {
        let detail = refused(&app, req, ExitCode::BadInput).await;
        assert!(detail.contains("slice 6"), "{detail}");
    }
    let subscriptions = app.get("/subscriptions").await.json();
    assert_eq!(subscriptions["subscriptions"], json!([]));
    let shown = app
        .get(&format!("/tasks/{task}?notes=true&outside=false"))
        .await
        .json();
    assert_eq!(shown["notes"], json!([]));
    assert_eq!(shown["task"]["status"], "in_progress");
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

fn changing(app: &App, dry_run: bool, changes: &Value) -> Req {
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
    let dry = app.send(changing(&app, true, &init)).await;
    dry.expect(StatusCode::OK);
    assert_eq!(app.get(path).await.json().get("root"), None);
    let done = app.send(changing(&app, false, &init)).await;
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

/// `at` shows the plan as it was and `since` what has changed, each for a date that the project's
/// events reach back to.
#[tokio::test]
async fn a_roadmap_is_read_as_it_was_and_with_what_has_changed() {
    let app = App::new();
    app.project().await;
    let begun = app.get("/projects").await.json()["projects"][0]["created_at"].clone();
    let begun = begun.as_str().unwrap();
    let path = "/projects/uwb/roadmap";
    let phase = create(&app, "Phase 1", "epic", None).await;
    let task = create(&app, "Ranging", "task", Some(&phase)).await;
    let init = json!([{"change": "root", "title": "UWB", "adopt_all": true}]);
    app.send(changing(&app, false, &init))
        .await
        .expect(StatusCode::OK);
    let date = app.clock.now();
    app.advance(SignedDuration::from_hours(1));
    let new = create(&app, "Filter", "task", Some(&phase)).await;
    let out = json!([{"change": "place", "task": task, "out": true}]);
    app.send(changing(&app, false, &out))
        .await
        .expect(StatusCode::OK);

    let ids = |plan: &Value| -> Vec<String> {
        let nodes = plan["nodes"].as_array().unwrap().iter();
        nodes
            .map(|n| n["id"].as_str().unwrap().to_owned())
            .collect()
    };
    let then = app.get(&format!("{path}?at={date}")).await.json();
    assert_eq!(
        (&then["at"], ids(&then)),
        (&json!(date), vec![phase.clone(), task.clone()])
    );
    let is = app.get(&format!("{path}?since={date}")).await.json();
    assert_eq!(
        (&is["since"], ids(&is)),
        (&json!(date), vec![phase.clone(), new.clone()])
    );
    assert_eq!(is["current"]["progress"]["added"], 1);
    let changes = is["changes"].as_array().unwrap();
    let kinds: Vec<(&Value, &Value)> = changes.iter().map(|c| (&c["kind"], &c["id"])).collect();
    assert_eq!(
        kinds,
        [
            (&json!("added"), &json!(new)),
            (&json!("moved"), &json!(task))
        ]
    );
    assert_eq!(changes[1]["from"]["id"], json!(phase));
    assert_eq!(
        (changes[1].get("to"), &changes[1]["reason"]),
        (None, &json!("why"))
    );
    assert!(changes[1]["actor"]["agent"].is_string());
    assert_eq!(
        app.get(&format!("{path}?at={begun}"))
            .await
            .json()
            .get("root"),
        None
    );

    let earlier = app.clock.now() - SignedDuration::from_hours(24);
    let to_come = app.clock.now() + SignedDuration::from_hours(1);
    for (query, told) in [
        (format!("at={to_come}"), "still to come"),
        (format!("at={earlier}"), "created or imported at"),
        (format!("since={earlier}"), "created or imported at"),
        (format!("at={date}&since={date}"), "give one of them"),
        (format!("at={date}&summary=true"), "summary"),
        (format!("since={date}&summary=true"), "summary"),
        ("at=yesterday".to_owned(), "at"),
    ] {
        let req = Req::get(&format!("{path}?{query}"));
        let detail = refused(&app, req, ExitCode::BadInput).await;
        assert!(detail.contains(told), "{query}: {detail}");
    }
    // Once the events of a date may have been archived, what is left of them isn't shown for it.
    app.advance(SignedDuration::from_hours(366 * 24));
    let req = Req::get(&format!("{path}?at={date}"));
    let detail = refused(&app, req, ExitCode::BadInput).await;
    assert!(detail.contains("365 days"), "{detail}");
    let nobodys = Req::get(&format!("/projects/nope/roadmap?at={}", app.clock.now()));
    refused(&app, nobodys, ExitCode::NotFound).await;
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
        let detail = refused(&app, changing(&app, false, &changes), code).await;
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
        let req = changing(&app, dry_run, &place);
        let req = req.header("muster-agent-launcher", "rex-agent");
        let detail = refused(&app, req, ExitCode::BadInput).await;
        assert!(detail.contains("rex-agent"), "{detail}");
    }
    let rev = app.get(&format!("/tasks/{task}")).await.json()["task"]["rev"].clone();
    assert_eq!(rev, 1);
    app.send(changing(&app, false, &place))
        .await
        .expect(StatusCode::OK);
}

/// The lines of an export of a project with a plan: `uwb-3` is the root, over the phase `uwb-1`,
/// and `uwb-2` is an epic under nothing.
async fn exported_plan() -> Vec<Value> {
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
    lines
}

fn import(lines: &[Value], key: &str) -> Req {
    let file: Vec<String> = lines.iter().map(ToString::to_string).collect();
    Req::new(Method::Post, "/import")
        .key(&format!("\"{key}\""))
        .raw(&file.join("\n"))
        .header("content-type", "application/x-ndjson")
}

/// An export has the plan, only an export shows a rank, and an import brings both back. A server
/// from before the roadmap loses them: an import's lines are open views, and a field it doesn't
/// know is passed over.
#[tokio::test]
async fn an_export_carries_the_plan_and_an_import_brings_it_back() {
    let lines = exported_plan().await;
    let other = App::new();
    other
        .send(import(&lines, "import"))
        .await
        .expect(StatusCode::OK);
    let copy = other.get("/export").await.text();
    let copy: Vec<Value> = copy
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(copy[0]["roadmap"], "uwb-3");
    assert_eq!(copy[1]["rank"], "i");
    let shown = other.get("/tasks/uwb-1").await.json();
    assert_eq!(shown["place"]["position"], json!({"at": 1, "of": 1}));

    // The root has to be an epic of the project in the file, under nothing.
    let mut task_root = lines.clone();
    task_root[3]["kind"] = json!("task");
    let mut no_root = lines.clone();
    no_root[0]["roadmap"] = json!("uwb-9");
    let mut under = lines.clone();
    let over = json!({"record": "link", "kind": "parent_of", "from": "uwb-2", "to": "uwb-3"});
    under.push(over);
    for (file, line, told) in [
        (&task_root, "line 1", "isn't one of the project's epics"),
        (&no_root, "line 1", "isn't one of the project's epics"),
        (&under, "line 6", "is a roadmap's root"),
    ] {
        let detail = refused(&App::new(), import(file, "import"), ExitCode::BadInput).await;
        assert!(detail.contains(told) && detail.contains(line), "{detail}");
    }
    // A rank is a place under a parent, so one whose parent isn't in the file goes.
    let mut loose = lines.clone();
    loose.retain(|line| line["record"] != "link");
    let bare = App::new();
    bare.send(import(&loose, "import"))
        .await
        .expect(StatusCode::OK);
    let copy = bare.get("/export").await.text();
    let first: Value = serde_json::from_str(copy.lines().nth(1).unwrap()).unwrap();
    assert_eq!((&first["id"], first.get("rank")), (&json!("uwb-1"), None));

    let other = App::new();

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
    other
        .send(import(&unknown, "import"))
        .await
        .expect(StatusCode::OK);
}

/// A task that is here already gets a parent from another file, with an event of its new place,
/// and a roadmap's root is refused one, at the link's line.
#[tokio::test]
async fn an_import_puts_a_task_that_is_here_under_its_own_but_no_root() {
    let lines = exported_plan().await;
    let other = App::new();
    let first = other.send(import(&lines, "import")).await;
    first.expect(StatusCode::OK);
    // Its one task goes over a task that is here.
    let into = |child: &str| {
        let mut project = lines[0].clone();
        project["key"] = json!("lib");
        project["repos"] = json!([]);
        project.as_object_mut().unwrap().remove("roadmap");
        let mut over = lines[1].clone();
        over["id"] = json!("lib-1");
        over.as_object_mut().unwrap().remove("rank");
        let link = json!({"record": "link", "kind": "parent_of", "from": "lib-1", "to": child});
        import(&[project, over, link], &format!("lib-over-{child}"))
    };
    let detail = refused(&other, into("uwb-3"), ExitCode::BadInput).await;
    assert!(
        detail.contains("line 3") && detail.contains("is a roadmap's root"),
        "{detail}"
    );
    // Any other task here does, with an event of its new place.
    other.send(into("uwb-2")).await.expect(StatusCode::OK);
    let shown = other.get("/tasks/uwb-2?events=true").await.json();
    let last = shown["events"].as_array().unwrap().last().unwrap();
    assert_eq!(last["verb"], "placed");
    let after = json!({"parent": "lib-1", "rank": null, "reason": "linked under lib-1",
        "imported": true});
    assert_eq!(last["after"], after);
}

/// Two linked projects come in one file at a time. If the child's comes first, its rank goes, and
/// the report names the task: the parent's file adds the link and doesn't hold the rank.
#[tokio::test]
async fn an_import_names_the_ranks_it_leaves_out() {
    let lines = exported_plan().await;
    let link = json!({"record": "link", "kind": "parent_of", "from": "lib-1", "to": "web-1"});
    let file = |key: &str, rank: Option<&str>| {
        let mut project = lines[0].clone();
        project["key"] = json!(key);
        project["repos"] = json!([]);
        project.as_object_mut().unwrap().remove("roadmap");
        let mut task = lines[1].clone();
        task["id"] = json!(format!("{key}-1"));
        task.as_object_mut().unwrap().remove("rank");
        if let Some(rank) = rank {
            task["rank"] = json!(rank);
        }
        import(&[project, task, link.clone()], key)
    };
    let rank_of = async |app: &App| {
        let export = app.get("/export").await.text();
        let mut lines = export
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap());
        let child = lines.find(|l| l["record"] == "task" && l["id"] == "web-1");
        child.unwrap().get("rank").cloned()
    };
    let (child, parent) = (file("web", Some("i")), file("lib", None));

    let app = App::new();
    let first = app.send(child.clone()).await;
    first.expect(StatusCode::OK);
    assert_eq!(first.json()["skipped_ranks"], json!(["web-1"]));
    assert_eq!(first.json()["skipped_links"].as_array().unwrap().len(), 1);
    let second = app.send(parent.clone()).await;
    second.expect(StatusCode::OK);
    assert_eq!(second.json().get("skipped_ranks"), None);
    assert_eq!(second.json()["links"], 1);
    assert_eq!(rank_of(&app).await, None);

    let app = App::new();
    for file in [parent, child] {
        let report = app.send(file).await;
        report.expect(StatusCode::OK);
        assert_eq!(report.json().get("skipped_ranks"), None);
    }
    assert_eq!(rank_of(&app).await, Some(json!("i")));
}
