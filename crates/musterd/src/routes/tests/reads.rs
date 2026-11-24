//! Each read: its parameters, its answer and its errors.

use axum::http::StatusCode;
use muster_core::ExitCode;
use serde_json::{Value, json};

use super::App;

fn ids(list: &Value) -> Vec<&str> {
    list["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn ready_lists_by_priority_with_label_and_limit_and_names_a_missing_project() {
    let app = App::new();
    app.project().await;
    for (title, priority, labels) in [
        ("low", 3, json!(["rf"])),
        ("high", 0, json!(["rf", "mac"])),
        ("mid", 2, json!([])),
    ] {
        app.post(
            "/tasks",
            &json!({"project": "uwb", "title": title, "priority": priority, "labels": labels}),
        )
        .await
        .expect(StatusCode::CREATED);
    }
    let all = app.get("/ready").await;
    all.expect(StatusCode::OK);
    assert_eq!(ids(&all.json()), ["uwb-2", "uwb-3", "uwb-1"]);
    let limited = app.get("/ready?limit=2&project=uwb").await.json();
    assert_eq!(ids(&limited), ["uwb-2", "uwb-3"]);
    let labelled = app.get("/ready?label=rf&label=mac").await.json();
    assert_eq!(ids(&labelled), ["uwb-2"]);
    let missing = app.get("/ready?project=nope").await;
    missing.expect_problem(ExitCode::NotFound);
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn list_filters_by_status_label_and_holder() {
    let app = App::new();
    app.project().await;
    let (a, b, _c) = (
        app.task("a").await,
        app.task("b").await,
        app.task("c").await,
    );
    app.patch(&format!("/tasks/{b}"), &json!({"add_labels": ["x"]}))
        .await;
    app.claim("mac:holder", &a).await;
    let open = app.get("/tasks?status=open").await.json();
    assert_eq!(ids(&open), ["uwb-2", "uwb-3"]);
    let both = app
        .get("/tasks?status=open&status=in_progress")
        .await
        .json();
    assert_eq!(ids(&both), ["uwb-1", "uwb-2", "uwb-3"]);
    assert_eq!(ids(&app.get("/tasks?label=x").await.json()), ["uwb-2"]);
    assert_eq!(
        ids(&app.get("/tasks?claimed_by=mac%3Aholder").await.json()),
        ["uwb-1"]
    );
    assert_eq!(ids(&app.get("/tasks?project=uwb").await.json()).len(), 3);
    app.get("/tasks?project=nope")
        .await
        .expect_problem(ExitCode::NotFound);
}

#[tokio::test]
async fn search_finds_a_task_once_and_says_where() {
    let app = App::new();
    app.project().await;
    let task = app.task("Calibrate the antenna").await;
    app.post(
        &format!("/tasks/{task}/notes"),
        &json!({"kind": "finding", "body": "the antenna drifts"}),
    )
    .await
    .expect(StatusCode::CREATED);
    app.task("Unrelated").await;
    let found = app.get("/search?q=antenna").await;
    found.expect(StatusCode::OK);
    let hits = found.json()["hits"].clone();
    assert_eq!(hits.as_array().unwrap().len(), 1, "{hits}");
    assert_eq!(hits[0]["task"]["id"], task.to_string());
    assert_eq!(hits[0]["matched"], json!(["title", "notes"]));
    assert_eq!(
        app.get("/search?q=antenna&project=uwb&limit=1")
            .await
            .json()["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(app.get("/search?q=zebra").await.json()["hits"], json!([]));
}

#[tokio::test]
async fn search_refuses_blank_text_and_a_missing_project() {
    let app = App::new();
    app.project().await;
    for path in [
        "/search?q=",
        "/search?q=%20%20",
        "/search",
        "/search?q=a&limit=0",
    ] {
        app.get(path).await.expect_problem(ExitCode::BadInput);
    }
    app.get("/search?q=a&project=nope")
        .await
        .expect_problem(ExitCode::NotFound);
}

#[tokio::test]
async fn show_gives_the_task_and_its_links_and_notes_and_events_only_when_asked() {
    let app = App::new();
    app.project().await;
    let (a, b) = (app.task("a").await, app.task("b").await);
    app.post(
        &format!("/tasks/{a}/links"),
        &json!({"kind": "blocks", "to": b.to_string()}),
    )
    .await;
    app.post(
        &format!("/tasks/{a}/notes"),
        &json!({"kind": "progress", "body": "x"}),
    )
    .await;
    let plain = app.get(&format!("/tasks/{a}")).await;
    plain.expect(StatusCode::OK);
    let plain = plain.json();
    assert_eq!(plain["task"]["id"], a.to_string());
    assert_eq!(plain["links"].as_array().unwrap().len(), 1);
    assert!(plain.get("notes").is_none() && plain.get("events").is_none());
    // From the other end, the edge shows too.
    assert_eq!(
        app.get(&format!("/tasks/{b}")).await.json()["links"][0]["from"],
        a.to_string()
    );
    let full = app
        .get(&format!("/tasks/{a}?notes=true&events=true"))
        .await
        .json();
    assert_eq!(full["notes"].as_array().unwrap().len(), 1);
    let verbs: Vec<_> = full["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["verb"].as_str().unwrap())
        .collect();
    assert_eq!(verbs, ["created", "linked", "note_added"]);

    let missing = app.get("/tasks/uwb-99").await;
    let problem = missing.expect_problem(ExitCode::NotFound);
    assert_eq!(problem.task(), Some(&"uwb-99".parse().unwrap()));
    app.get("/tasks/not-an-id")
        .await
        .expect_problem(ExitCode::BadInput);
    app.get(&format!("/tasks/{a}?notes=maybe"))
        .await
        .expect_problem(ExitCode::BadInput);
}

#[tokio::test]
async fn graph_shows_blocks_and_parent_edges_within_the_depth_and_no_others() {
    let app = App::new();
    app.project().await;
    let ids: Vec<_> = {
        let mut ids = Vec::new();
        for title in ["a", "b", "c", "d", "e"] {
            ids.push(app.task(title).await);
        }
        ids
    };
    for (kind, from, to) in [
        ("blocks", 0, 1),
        ("blocks", 1, 2),
        ("blocks", 2, 3),
        ("relates_to", 0, 4),
    ] {
        app.post(
            &format!("/tasks/{}/links", ids[from]),
            &json!({"kind": kind, "to": ids[to].to_string()}),
        )
        .await
        .expect(StatusCode::CREATED);
    }
    let graph = app.get(&format!("/tasks/{}/graph?depth=2", ids[0])).await;
    graph.expect(StatusCode::OK);
    let graph = graph.json();
    assert_eq!(graph["root"], "uwb-1");
    let edges: Vec<_> = graph["links"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                l["kind"].as_str().unwrap(),
                l["from"].as_str().unwrap(),
                l["to"].as_str().unwrap(),
            )
        })
        .collect();
    assert!(
        edges.iter().all(|(kind, _, _)| *kind == "blocks"),
        "{edges:?}"
    );
    assert!(edges.contains(&("blocks", "uwb-1", "uwb-2")));
    assert!(
        !edges.contains(&("blocks", "uwb-3", "uwb-4")),
        "past the depth: {edges:?}"
    );
    let deeper = app.get(&format!("/tasks/{}/graph", ids[0])).await.json();
    assert!(deeper["links"].as_array().unwrap().len() > edges.len());
    app.get("/tasks/uwb-99/graph")
        .await
        .expect_problem(ExitCode::NotFound);
    app.get(&format!("/tasks/{}/graph?depth=0", ids[0]))
        .await
        .expect_problem(ExitCode::BadInput);
}

#[tokio::test]
async fn events_come_in_commit_order_a_page_at_a_time() {
    let app = App::new();
    app.project().await;
    for title in ["a", "b", "c", "d", "e"] {
        app.task(title).await;
    }
    let everything = app.get("/events").await;
    everything.expect(StatusCode::OK);
    let everything = everything.json();
    let all = everything["events"].as_array().unwrap().clone();
    assert!(all.len() >= 5, "{everything}");
    assert!(everything.get("next").is_none(), "{everything}");

    let mut collected = Vec::new();
    let mut path = "/events?limit=2".to_owned();
    let mut pages = 0;
    loop {
        let page = app.get(&path).await.json();
        let events = page["events"].as_array().unwrap();
        assert!(
            events.len() <= 2,
            "a page holds at most limit events: {page}"
        );
        collected.extend(events.iter().cloned());
        pages += 1;
        match page.get("next") {
            Some(next) => path = format!("/events?limit=2&after={}", next.as_str().unwrap()),
            None => break,
        }
        assert!(pages < 50, "paging never ended");
    }
    assert_eq!(
        collected, all,
        "the pages add up to the whole feed, none twice"
    );
    assert!(pages >= 3, "{pages}");
}

#[tokio::test]
async fn events_refuse_a_bad_cursor_and_a_limit_over_the_maximum() {
    let app = App::new();
    for path in [
        "/events?after=zzz",
        "/events?limit=0",
        "/events?limit=1001",
        "/events?after=1&after=2",
    ] {
        app.get(path).await.expect_problem(ExitCode::BadInput);
    }
    app.get("/events?limit=1000").await.expect(StatusCode::OK);
}

#[tokio::test]
async fn status_reports_the_versions_and_the_servers_own_clock() {
    let app = App::new();
    let status = app.get("/status").await;
    status.expect(StatusCode::OK);
    let status = status.json();
    assert_eq!(status["api_version"], 1);
    assert_eq!(status["min_cli_version"], crate::MIN_CLI_VERSION);
    assert_eq!(status["server_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(status["now"], app.clock.now().to_string());
    assert!(status["schema_version"].is_number());
    assert!(status["surrealdb_version"].is_string());
    // What it read is what the version headers carry from now on.
    let next = app.get("/projects").await;
    assert_eq!(
        next.headers["muster-schema-version"],
        status["schema_version"].to_string().as_str()
    );
    app.get("/status?x=1")
        .await
        .expect_problem(ExitCode::BadInput);
}

#[tokio::test]
async fn graph_reaches_edges_only_through_blocks_and_parent_edges() {
    // a relates_to b, and b blocks c: c neither blocks a nor is blocked by it, so b's edge
    // isn't in a's graph, though the store's walk of every kind reaches it in two hops.
    let app = App::new();
    app.project().await;
    let mut ids = Vec::new();
    for title in ["a", "b", "c", "d"] {
        ids.push(app.task(title).await);
    }
    for (kind, from, to) in [("relates_to", 0, 1), ("blocks", 1, 2), ("blocks", 3, 0)] {
        app.post(
            &format!("/tasks/{}/links", ids[from]),
            &json!({"kind": kind, "to": ids[to].to_string()}),
        )
        .await
        .expect(StatusCode::CREATED);
    }
    let graph = app
        .get(&format!("/tasks/{}/graph?depth=3", ids[0]))
        .await
        .json();
    let edges: Vec<_> = graph["links"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                l["kind"].as_str().unwrap().to_owned(),
                l["from"].as_str().unwrap().to_owned(),
                l["to"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        edges,
        [("blocks".to_owned(), ids[3].to_string(), ids[0].to_string())],
        "only d blocks a: {edges:?}"
    );
}
