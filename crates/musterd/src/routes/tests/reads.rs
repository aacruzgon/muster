//! Each read: its parameters, its answer and its errors.

use axum::http::StatusCode;
use jiff::SignedDuration;
use muster_core::ExitCode;
use serde_json::{Value, json};

use super::{App, t0};
use crate::routes::tasks::PAGES_AT_ONCE;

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
async fn a_project_graph_takes_a_page_turn_and_gives_it_back() {
    let app = App::new();
    app.project().await;
    let mut running = Vec::new();
    for _ in 0..PAGES_AT_ONCE {
        running.push(app.state.pages().page().await.unwrap());
    }
    let busy = app.get("/projects/uwb/graph").await;
    busy.expect_problem(ExitCode::Busy);
    assert_eq!(busy.headers["retry-after"], "1");
    // What is asked for is checked before the wait.
    app.get("/projects/uwb/graph?hops=7")
        .await
        .expect_problem(ExitCode::BadInput);
    // With one turn free, an answer and an error each give it back.
    drop(running.pop().unwrap());
    app.get("/projects/nope/graph")
        .await
        .expect_problem(ExitCode::NotFound);
    app.get("/projects/uwb/graph").await.expect(StatusCode::OK);
    drop(app.state.pages().page().await.unwrap());
}

#[tokio::test]
async fn a_project_graph_starts_at_the_frontier_and_goes_two_hops() {
    let app = App::new();
    app.project().await;
    for n in 1..=5 {
        app.task(&format!("t{n}")).await;
    }
    for n in 1..=4 {
        app.post(
            &format!("/tasks/uwb-{n}/links"),
            &json!({"kind": "blocks", "to": format!("uwb-{}", n + 1)}),
        )
        .await
        .expect(StatusCode::CREATED);
    }
    let named = |graph: &Value| -> Vec<String> {
        let tasks = graph["tasks"].as_array().unwrap().iter();
        tasks
            .map(|t| {
                format!("{} {} {}", t["id"], t["display"], t["downstream_open"]).replace('"', "")
            })
            .collect()
    };
    let graph = app.get("/projects/uwb/graph").await.json();
    assert_eq!(
        named(&graph),
        ["uwb-1 ready 4", "uwb-2 waiting 3", "uwb-3 waiting 2"]
    );
    assert_eq!(graph["project"], "uwb");
    assert_eq!(graph["links"].as_array().unwrap().len(), 2);
    for absent in ["truncated", "chains_truncated", "closed_truncated"] {
        assert!(graph.get(absent).is_none(), "{absent}");
    }
    assert!(graph["tasks"][0].get("subtasks").is_none());

    app.claim("mac:w1", &"uwb-1".parse().unwrap()).await;
    let graph = app
        .get("/projects/uwb/graph?frontier=claimed&frontier=ready&hops=0")
        .await
        .json();
    assert_eq!(named(&graph), ["uwb-1 claimed 4"]);
    assert_eq!(graph["tasks"][0]["claimed_by"], "mac:w1");
    let none = app.get("/projects/uwb/graph?frontier=ready").await.json();
    assert_eq!(none["tasks"], json!([]));

    for bad in [
        "hops=7",
        "hops=-1",
        "hops=two",
        "hops=1&hops=2",
        "frontier=closed",
        "frontier=on_you",
        "depth=2",
    ] {
        app.get(&format!("/projects/uwb/graph?{bad}"))
            .await
            .expect_problem(ExitCode::BadInput);
    }
    // The statuses offered instead are those it takes.
    let unknown = app.get("/projects/uwb/graph?frontier=on_you").await.json();
    assert_eq!(
        unknown["detail"],
        "frontier is one of claimed, on_person, ready, waiting, deferred, blocked"
    );
}

/// A chain through another project past what is followed is told apart from work left out.
#[tokio::test]
async fn a_project_graph_says_a_chain_elsewhere_was_too_long_to_follow() {
    let app = App::new();
    app.project().await;
    app.post("/projects", &json!({"key": "web", "name": "Web"}))
        .await
        .expect(StatusCode::CREATED);
    app.task("first").await;
    let mut last = "uwb-1".to_owned();
    for n in 1..=40 {
        app.post("/tasks", &json!({"project": "web", "title": "next"}))
            .await
            .expect(StatusCode::CREATED);
        let next = format!("web-{n}");
        app.post(
            &format!("/tasks/{last}/links"),
            &json!({"kind": "blocks", "to": next}),
        )
        .await
        .expect(StatusCode::CREATED);
        last = next;
    }
    let graph = app.get("/projects/uwb/graph").await.json();
    assert_eq!(graph["chains_truncated"], true);
    assert!(graph.get("truncated").is_none());
    let graph = app.get("/projects/web/graph?frontier=waiting").await.json();
    assert!(graph.get("chains_truncated").is_none());
}

#[tokio::test]
async fn lists_and_histories_share_a_cap_but_plain_show_and_search_stay_free() {
    let app = App::new();
    app.project().await;
    app.task("antenna").await;
    // Occupy every turn on the same state the router clones for each request.
    let mut running = Vec::new();
    for _ in 0..PAGES_AT_ONCE {
        running.push(app.state.pages().page().await.unwrap());
    }
    let (list, notes, events, both) = tokio::join!(
        app.get("/tasks?limit=1&after=uwb-1"),
        app.get("/tasks/uwb-1?notes=true&notes_limit=1"),
        app.get("/tasks/uwb-1?events=true&events_after=1.0"),
        app.get("/tasks/uwb-1?notes=true&events=true"),
    );
    for busy in [list, notes, events, both] {
        busy.expect_problem(ExitCode::Busy);
        assert_eq!(busy.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(busy.headers["retry-after"], "1");
    }
    app.get("/tasks/uwb-1").await.expect(StatusCode::OK);
    app.get("/search?q=antenna").await.expect(StatusCode::OK);
    // Validation still precedes the wait.
    for path in [
        "/tasks?limit=501",
        "/tasks/uwb-1?notes=true&notes_limit=501",
    ] {
        app.get(path).await.expect_problem(ExitCode::BadInput);
    }

    // A queued list waits past a search's 400 ms and gets the next turn. With only that
    // turn free, both routes must give it back on success and on a store error.
    let mut waiting = std::pin::pin!(app.get("/tasks?project=nope"));
    let early = tokio::time::timeout(std::time::Duration::from_millis(600), &mut waiting).await;
    assert!(early.is_err(), "answered before a turn came free");
    drop(running.pop().unwrap());
    waiting.await.expect_problem(ExitCode::NotFound);
    app.get("/tasks/uwb-2?notes=true")
        .await
        .expect_problem(ExitCode::NotFound);
    app.get("/tasks/uwb-1?notes=true&events=true")
        .await
        .expect(StatusCode::OK);
    app.get("/tasks").await.expect(StatusCode::OK);
    drop(app.state.pages().page().await.unwrap());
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
async fn search_refuses_blank_wordless_or_stopword_text_and_a_missing_project() {
    let app = App::new();
    app.project().await;
    for path in [
        "/search?q=",
        "/search?q=%20%20",
        // Text with no letter or digit has no word to look for.
        "/search?q=%3F%21",
        "/search?q=...%20--",
        // Text of stopwords alone has no word that search looks for.
        "/search?q=the",
        "/search?q=In%20the",
        "/search",
        "/search?q=x&limit=0",
    ] {
        app.get(path).await.expect_problem(ExitCode::BadInput);
    }
    app.get("/search?q=x&project=nope")
        .await
        .expect_problem(ExitCode::NotFound);
}

#[tokio::test]
async fn search_accepts_large_limits_and_returns_at_most_500_hits() {
    let app = App::new();
    app.project().await;
    for n in 1..=501 {
        app.task(&format!("antenna {n}")).await;
    }
    for (query, expected) in [
        ("", 20),
        ("&limit=499", 499),
        ("&limit=500", 500),
        ("&limit=501", 500),
        ("&project=uwb&limit=4294967295", 500),
    ] {
        let response = app.get(&format!("/search?q=antenna{query}")).await;
        response.expect(StatusCode::OK);
        assert_eq!(
            response.json()["hits"].as_array().unwrap().len(),
            expected,
            "{query}"
        );
    }
}

#[tokio::test]
async fn searches_across_every_project_past_the_cap_are_busy_but_one_project_is_not_held() {
    let app = App::new();
    app.project().await;
    app.task("Calibrate the antenna").await;
    // The turn taken, as by a search across every project still running (#151).
    let _running = app.state.searches().across().await.unwrap();
    let found = app.get("/search?q=antenna&project=uwb").await;
    found.expect(StatusCode::OK);
    assert_eq!(found.json()["hits"].as_array().unwrap().len(), 1);
    let busy = app.get("/search?q=antenna").await;
    busy.expect_problem(ExitCode::Busy);
    assert_eq!(busy.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(busy.headers.contains_key("retry-after"));
}

#[tokio::test]
async fn a_search_across_every_project_gives_its_turn_back_when_it_answers() {
    let app = App::new();
    app.project().await;
    app.task("Calibrate the antenna").await;
    for _ in 0..3 {
        let found = app.get("/search?q=antenna").await;
        found.expect(StatusCode::OK);
        assert_eq!(found.json()["hits"].as_array().unwrap().len(), 1);
    }
    let refused = app.get("/search?q=").await;
    refused.expect_problem(ExitCode::BadInput);
    // Every answer gave its turn back, and a refused one took none: the next is taken at once.
    let next = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        app.state.searches().across(),
    )
    .await;
    assert!(matches!(next, Ok(Ok(_))), "the turn was free");
}

#[tokio::test]
async fn a_punctuation_word_among_real_words_is_dropped_by_the_search() {
    let app = App::new();
    app.project().await;
    app.task("Fix the antenna").await;
    for path in ["/search?q=antenna%20%3F%21", "/search?q=%3F%21%20antenna"] {
        let found = app.get(path).await;
        assert_eq!(found.json()["hits"].as_array().unwrap().len(), 1, "{path}");
    }
}

#[tokio::test]
async fn graph_defaults_to_three_hops_and_checks_depth_and_root() {
    let app = App::new();
    app.project().await;
    for title in ["first", "second", "third", "fourth", "fifth"] {
        app.task(title).await;
    }
    for n in 1..=4 {
        app.post(
            &format!("/tasks/uwb-{n}/links"),
            &json!({"kind":"blocks", "to":format!("uwb-{}", n+1)}),
        )
        .await
        .expect(StatusCode::CREATED);
    }
    let path = "/tasks/uwb-1/graph";
    let graph = app.get(path).await.json();
    assert_eq!(graph["root"], "uwb-1");
    assert_eq!(graph["links"].as_array().unwrap().len(), 3);
    assert!(graph.get("truncated").is_none());
    let short = app.get(&format!("{path}?depth=1")).await.json();
    assert_eq!(
        short["links"],
        json!([{"from":"uwb-1","kind":"blocks","to":"uwb-2"}])
    );
    for query in [
        "depth=0",
        "depth=-1",
        "depth=1&depth=2",
        "depth=4294967296",
        "hops=2",
    ] {
        app.get(&format!("{path}?{query}"))
            .await
            .expect_problem(ExitCode::BadInput);
    }
    app.get("/tasks/uwb-99/graph")
        .await
        .expect_problem(ExitCode::NotFound);
}

#[tokio::test]
async fn graph_names_each_task_and_says_when_it_left_links_out() {
    let app = App::new();
    app.project().await;
    let root = app.task("root").await;
    let blocker = app.task("blocker").await;
    app.post(
        &format!("/tasks/{blocker}/links"),
        &json!({"kind":"blocks", "to":"uwb-1"}),
    )
    .await
    .expect(StatusCode::CREATED);
    app.post(&format!("/tasks/{blocker}/claim"), &json!({"lease": "10m"}))
        .await
        .expect(StatusCode::OK);
    app.post(
        &format!("/tasks/{root}/block"),
        &json!({"on": "person", "reason": "asked"}),
    )
    .await
    .expect(StatusCode::OK);
    let graph = app.get("/tasks/uwb-1/graph").await.json();
    assert_eq!(
        graph["tasks"],
        json!([
            {"id":"uwb-1", "title":"root", "kind":"task", "status":"blocked",
             "blocked_on":"person"},
            {"id":"uwb-2", "title":"blocker", "kind":"task", "status":"in_progress",
             "claimed_by": graph["tasks"][1]["claimed_by"]},
        ])
    );
    assert!(graph["tasks"][1]["claimed_by"].is_string(), "{graph}");

    // 510 more blockers make 512 tasks, the limit; the next one is left out.
    for n in 3..=513 {
        app.post(
            "/tasks",
            &json!({"project": "uwb", "title": format!("blocker {n}"), "blocks": ["uwb-1"]}),
        )
        .await
        .expect(StatusCode::CREATED);
        if n >= 512 {
            let graph = app.get("/tasks/uwb-1/graph").await.json();
            assert_eq!(graph["links"].as_array().unwrap().len(), 511, "{n}");
            assert_eq!(graph.get("truncated"), (n == 513).then_some(&json!(true)));
        }
    }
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
async fn export_streams_projects_tasks_links_and_notes_as_ndjson_without_tokens() {
    let app = App::new();

    // Empty store returns 200 OK with application/x-ndjson and empty body.
    let empty = app.get("/export").await;
    empty.expect(StatusCode::OK);
    assert_eq!(
        empty.headers[axum::http::header::CONTENT_TYPE],
        "application/x-ndjson"
    );
    assert!(empty.bytes.is_empty(), "{}", empty.text());

    // Seed project, tasks (one claimed), link, and note.
    app.project().await;
    let a = app.task("first").await;
    let b = app.task("second").await;
    let token = app.claim("mac:w1", &a).await;
    app.post(
        &format!("/tasks/{a}/links"),
        &json!({"kind": "blocks", "to": b.to_string()}),
    )
    .await
    .expect(StatusCode::CREATED);
    app.post(
        &format!("/tasks/{a}/notes"),
        &json!({"kind": "finding", "body": "found it"}),
    )
    .await
    .expect(StatusCode::CREATED);

    let reply = app.get("/export").await;
    reply.expect(StatusCode::OK);
    assert_eq!(
        reply.headers[axum::http::header::CONTENT_TYPE],
        "application/x-ndjson"
    );
    let text = reply.text();
    assert!(
        !text.contains(&token),
        "claim token leaked in export: {text}"
    );
    assert!(text.ends_with('\n'), "{text:?}");

    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let tags: Vec<&str> = lines
        .iter()
        .map(|v| v["record"].as_str().unwrap())
        .collect();
    assert_eq!(tags, ["project", "task", "task", "link", "note"]);
    assert_eq!(lines[0]["key"], "uwb");
    assert_eq!(lines[1]["id"], a.to_string());
    assert!(lines[1]["claim"].is_object());
    assert!(lines[1]["claim"].get("token").is_none());
    assert_eq!(lines[2]["id"], b.to_string());
    assert_eq!(lines[3]["kind"], "blocks");
    assert_eq!(lines[4]["body"], "found it");

    // An undeclared query parameter is refused, and a value that isn't the parameter's.
    for query in [
        "projects=uwb",
        "project=UWB",
        "procedures=yes",
        "procedures=",
    ] {
        app.get(&format!("/export?{query}"))
            .await
            .expect_problem(ExitCode::BadInput);
    }
}

/// `procedure` lines are sent only when asked for, since a CLI from before procedures takes no
/// record it doesn't know; and one project's lines are its share of the whole.
#[tokio::test]
async fn an_export_has_definitions_only_when_asked_and_can_hold_one_project() {
    let app = App::new();
    let at = "2026-12-13T00:00:00Z";
    let mut file = Vec::new();
    for key in ["uwb", "web"] {
        file.push(
            json!({"record": "project", "key": key, "name": key, "repos": [],
                         "next_number": 2, "created_at": at}),
        );
        file.push(json!({"record": "procedure", "project": key, "name": "chore", "version": 1,
                         "defined_by": "mac:orch", "defined_at": at,
                         "definition": {"name": "chore", "step": [{"name": "do", "kind": "work"}]}}));
        file.push(
            json!({"record": "task", "schema": "muster.task/1", "id": format!("{key}-1"),
                         "title": key, "body": "", "kind": "task", "priority": 2, "status": "open",
                         "labels": [], "acceptance": [], "files": [], "claim_epoch": 0, "rev": 1,
                         "created_at": at, "updated_at": at}),
        );
        file.push(
            json!({"record": "note", "task": format!("{key}-1"), "author": "mac:w",
                         "kind": "finding", "body": "x", "created_at": at}),
        );
    }
    file.push(json!({"record": "link", "kind": "blocks", "from": "web-1", "to": "uwb-1"}));
    let file: Vec<String> = file.iter().map(ToString::to_string).collect();
    let import = super::Req::new(muster_api::Method::Post, "/import")
        .key(&app.fresh_key())
        .raw(&file.join("\n"))
        .header("content-type", "application/x-ndjson");
    app.send(import).await.expect(StatusCode::OK);

    for (query, tags) in [
        ("", "project project task task link note note"),
        (
            "?procedures=false",
            "project project task task link note note",
        ),
        (
            "?procedures=true",
            "project project procedure procedure task task link note note",
        ),
        ("?project=uwb", "project task link note"),
        (
            "?procedures=true&project=uwb",
            "project procedure task link note",
        ),
    ] {
        let reply = app.get(&format!("/export{query}")).await;
        reply.expect(StatusCode::OK);
        let lines: Vec<Value> = reply
            .text()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let got: Vec<&str> = lines
            .iter()
            .map(|l| l["record"].as_str().unwrap())
            .collect();
        assert_eq!(got.join(" "), tags, "{query}");
        for line in lines.iter().filter(|l| l["record"] == "procedure") {
            assert_eq!(line["definition"]["step"][0]["name"], "do", "{line}");
            assert_eq!(line["defined_by"], "mac:orch");
        }
    }
    app.get("/export?project=gone")
        .await
        .expect_problem(ExitCode::NotFound);
}

#[tokio::test]
async fn an_export_whose_page_fails_after_it_started_is_cut_off_not_ended() {
    use std::net::{IpAddr, SocketAddr};

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Request, header};
    use http_body_util::BodyExt as _;
    use muster_core::TaskRecord;
    use muster_store::Store as _;
    use tower::ServiceExt as _;

    let app = App::new();
    app.project().await;
    let a = app.task("first").await;
    // A task the schema would refuse: in progress with no claim. The projects, the first
    // page, are read before the answer starts; the tasks' page then fails.
    let mut raw =
        serde_json::to_value(TaskRecord::from(app.store.task(&a).await.unwrap())).unwrap();
    raw["status"] = json!("in_progress");
    app.store.plant_record(raw).unwrap();

    let mut request = Request::builder()
        .uri("/v1/export")
        .header(header::AUTHORIZATION, "Bearer mac-token")
        .header("muster-agent", "mac:w1")
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::new(IpAddr::V4(super::MAC), 40000)));
    let response = app.routes.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
    let line: Value = serde_json::from_slice(&first).unwrap();
    assert_eq!(line["record"], "project");
    assert!(
        body.frame().await.unwrap().is_err(),
        "a failed page must break the answer, not end it"
    );
}

#[tokio::test]
async fn list_pages_in_id_order_and_names_where_the_next_page_starts() {
    let app = App::new();
    app.project().await;
    for title in ["a", "b", "c"] {
        app.task(title).await;
    }
    let first = app.get("/tasks?limit=2").await.json();
    assert_eq!(ids(&first), ["uwb-1", "uwb-2"]);
    assert_eq!(first["next"], "uwb-2");
    let last = app.get("/tasks?limit=2&after=uwb-2").await.json();
    assert_eq!(ids(&last), ["uwb-3"]);
    assert!(last.get("next").is_none());
    let exact = app.get("/tasks?limit=3").await.json();
    assert_eq!(ids(&exact).len(), 3);
    assert!(exact.get("next").is_none());
    app.get("/tasks?limit=0")
        .await
        .expect_problem(ExitCode::BadInput);
}

/// A page's bounds (#151): no `limit` is 100, 500 is the most, a `limit` over 500 (`u32::MAX`
/// included), one that isn't one whole number from 1 and an `after` that isn't one task id are
/// refused, and an `after` that names no task of the project is still a place in id order:
/// another project's id before this one starts the list at its first task, one after it,
/// or a number never issued, leaves nothing.
#[tokio::test]
async fn list_pages_hold_100_by_default_refuse_over_500_and_read_after_as_a_place_in_id_order() {
    let app = App::new();
    app.project().await;
    for n in 1..=502 {
        app.task(&format!("t{n}")).await;
    }
    let default = app.get("/tasks?project=uwb").await.json();
    assert_eq!(ids(&default).len(), 100);
    assert_eq!(ids(&default)[99], "uwb-100");
    assert_eq!(default["next"], "uwb-100");
    let most = app.get("/tasks?project=uwb&limit=500").await.json();
    assert_eq!(ids(&most).len(), 500);
    assert_eq!(most["next"], "uwb-500");
    let rest = app
        .get("/tasks?project=uwb&limit=500&after=uwb-500")
        .await
        .json();
    assert_eq!(ids(&rest), ["uwb-501", "uwb-502"]);
    assert!(rest.get("next").is_none());
    for bad in [
        "limit=-1",
        "limit=abc",
        "limit=1.5",
        "limit=",
        "limit=501",
        "limit=4294967295",
        "limit=4294967296",
        "limit=2&limit=3",
        "after=uwb",
        "after=uwb-0",
        "after=uwb-01",
        "after=UWB-1",
        "after=uwb-1&after=uwb-2",
    ] {
        let problem = app
            .get(&format!("/tasks?{bad}"))
            .await
            .expect_problem(ExitCode::BadInput);
        assert!(!problem.detail().is_empty(), "{bad}");
    }
    let over = app
        .get("/tasks?limit=501")
        .await
        .expect_problem(ExitCode::BadInput);
    assert_eq!(over.detail(), "limit is at most 500");
    let before = app
        .get("/tasks?project=uwb&limit=2&after=aaa-7")
        .await
        .json();
    assert_eq!(ids(&before), ["uwb-1", "uwb-2"]);
    for past in ["zzz-1", "uwb-9999"] {
        let none = app
            .get(&format!("/tasks?project=uwb&after={past}"))
            .await
            .json();
        assert!(ids(&none).is_empty(), "{past}");
        assert!(none.get("next").is_none(), "{past}");
    }
}

#[tokio::test]
async fn agents_lists_every_machines_agents_with_their_claims_and_the_retired_when_asked() {
    use muster_store::Store as _;

    let app = App::new();
    app.project().await;
    let (a, b, c) = (
        app.task("a").await,
        app.task("b").await,
        app.task("c").await,
    );
    app.claim("mac:holder", &c).await;
    app.claim("mac:holder", &a).await;
    app.send(
        super::Req::write(
            muster_api::Method::Post,
            &format!("/tasks/{b}/claim"),
            &json!({}),
        )
        .debian("debian:w9")
        .header("muster-agent-kind", "codex")
        .header("muster-agent-launcher", "rex-agent")
        .header("muster-agent-run", "w9")
        .header("muster-agent-orchestrator", "mac:orch")
        .key(&app.fresh_key()),
    )
    .await
    .expect(StatusCode::OK);

    // Asked from the other machine: every machine's agents, in id order, each with the
    // tasks it holds in id order, and no token anywhere.
    let reply = app
        .send(super::Req::get("/agents").debian("debian:reader"))
        .await;
    reply.expect(StatusCode::OK);
    let list = reply.json();
    let agents = list["agents"].as_array().unwrap();
    let names: Vec<&str> = agents
        .iter()
        .map(|a| a["agent"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["debian:reader", "debian:w9", "mac:holder", "mac:w1"]
    );
    let w9 = &agents[1];
    assert_eq!(w9["machine"], "debian");
    assert_eq!(w9["name"], "w9");
    assert_eq!(w9["kind"], "codex");
    assert_eq!(w9["launcher"], "rex-agent");
    assert_eq!(w9["run"], "w9");
    // On another machine than its worker's, and shown though it made no request itself.
    assert_eq!(w9["orchestrator"], "mac:orch");
    assert!(agents[2].get("orchestrator").is_none(), "{}", agents[2]);
    assert_eq!(w9["claims"], json!([b.to_string()]));
    assert!(w9.get("retired_at").is_none(), "{w9}");
    assert_eq!(agents[2]["claims"], json!([a.to_string(), c.to_string()]));
    assert_eq!(agents[2]["kind"], "other");
    assert_eq!(agents[3]["claims"], json!([]));
    let text = reply.text();
    for word in ["token", "push", "inbox"] {
        assert!(!text.contains(word), "{word} in {text}");
    }

    // A retired agent is listed only with `retired=true`, with when it was retired.
    app.advance(SignedDuration::from_hours(31 * 24));
    let cut = app.clock.now() - SignedDuration::from_hours(30 * 24);
    assert_eq!(app.store.retire_agents(cut).await.unwrap().len(), 4);
    let live = app.get("/agents").await.json();
    assert_eq!(
        live["agents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["agent"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["mac:w1"],
        "the caller, seen again"
    );
    let all = app.get("/agents?retired=true").await.json();
    let all = all["agents"].as_array().unwrap();
    assert_eq!(all.len(), 4, "the three retired, and the caller");
    assert!(all[0]["retired_at"].is_string(), "{}", all[0]);
    assert_eq!(app.get("/agents?retired=false").await.json(), live);

    app.get("/agents?retired=yes")
        .await
        .expect_problem(ExitCode::BadInput);
    app.get("/agents?machine=mac")
        .await
        .expect_problem(ExitCode::BadInput);
}

#[tokio::test]
async fn a_passive_read_leaves_its_agent_as_it_was_and_only_a_get_may_be_one() {
    use super::Req;

    let app = App::new();
    let human = super::agent("mac:human");
    let passive = |path: &str| {
        Req::get(path)
            .agent("mac:human")
            .header("muster-agent-passive", "true")
    };
    // Never seen: a passive read answers and records nothing.
    for path in ["/push", "/inbox", "/agents", "/subscriptions"] {
        app.send(passive(path)).await.expect(StatusCode::OK);
    }
    assert_eq!(app.store.agent(&human), None);

    // Seen once; past the minute, a passive read neither refreshes `last_seen` nor rewrites
    // what the agent reported.
    app.send(
        Req::get("/push")
            .agent("mac:human")
            .header("muster-agent-model", "eyes"),
    )
    .await
    .expect(StatusCode::OK);
    let seen = app.store.agent(&human).unwrap();
    app.advance(SignedDuration::from_mins(5));
    app.send(passive("/inbox").header("muster-agent-kind", "claude"))
        .await
        .expect(StatusCode::OK);
    app.send(passive("/push")).await.expect(StatusCode::OK);
    assert_eq!(app.store.agent(&human).unwrap(), seen);
    // Nor does a refused query: the request is still passive.
    app.send(passive("/agents?nope=1"))
        .await
        .expect_problem(ExitCode::BadInput);
    assert_eq!(app.store.agent(&human).unwrap(), seen);
    // An ordinary read then refreshes it.
    app.send(Req::get("/push").agent("mac:human"))
        .await
        .expect(StatusCode::OK);
    assert!(app.store.agent(&human).unwrap().last_seen > seen.last_seen);

    // A write may not be passive: refused before anything is written.
    let write = app
        .send(
            Req::write(muster_api::Method::Post, "/push", &json!({"target": "rex"}))
                .agent("mac:writer")
                .header("muster-agent-passive", "true")
                .key(&app.fresh_key()),
        )
        .await;
    let problem = write.expect_problem(ExitCode::BadInput);
    assert!(
        problem.detail().contains("Muster-Agent-Passive"),
        "{}",
        problem.detail()
    );
    assert_eq!(app.store.agent(&super::agent("mac:writer")), None);
    // And only `true` says passive.
    app.send(
        Req::get("/push")
            .agent("mac:other")
            .header("muster-agent-passive", "yes"),
    )
    .await
    .expect_problem(ExitCode::BadInput);
}

/// A Linux machine's report, its load `load`.
fn report(load: f64) -> Value {
    json!({
        "cpus": 16, "load": load, "cpu_pressure": 1.5,
        "memory_total_mib": 64000, "memory_available_mib": 20000, "memory_pressure": 0.25,
        "swap_total_mib": 8192, "swap_used_mib": 100,
        "disk_total_mib": 1_900_000, "disk_free_mib": 700_000,
        "gpus": [{"busy_percent": 87, "memory_used_mib": 6000, "memory_total_mib": 8192}]
    })
}

#[tokio::test]
async fn a_machine_gets_one_sample_each_thirty_seconds_and_a_sooner_report_writes_nothing() {
    let app = App::new();
    let post = |load: f64| {
        super::Req::write(muster_api::Method::Post, "/machines", &report(load))
            .key(&app.fresh_key())
            .debian("debian:muster-host")
    };
    let first = app.send(post(1.0)).await;
    first.expect(StatusCode::OK);
    let first = first.json();

    // Sooner than 30 s: answered with the sample kept, not the one sent.
    app.advance(SignedDuration::from_secs(29));
    let soon = app.send(post(2.0)).await;
    soon.expect(StatusCode::OK);
    assert_eq!(soon.json(), first);
    // Another machine has its own turn.
    app.send(
        super::Req::write(muster_api::Method::Post, "/machines", &report(9.0))
            .key(&app.fresh_key())
            .agent("mac:muster-host"),
    )
    .await
    .expect(StatusCode::OK);

    app.advance(SignedDuration::from_secs(1));
    let later = app.send(post(3.0)).await;
    later.expect(StatusCode::OK);
    assert_eq!(later.json()["samples"][0]["load"], 3.0);

    let list = app.get("/machines").await.json();
    let loads: Vec<Vec<f64>> = list["machines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            m["samples"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["load"].as_f64().unwrap())
                .collect()
        })
        .collect();
    assert_eq!(loads, [vec![1.0, 3.0], vec![9.0]], "{list}");
}

/// A report that takes the machine's turn but stores nothing, a retry answered from its
/// record or a reused key refused, gives the turn back: the next report is written, not
/// answered with a sample that was never kept.
#[tokio::test]
async fn a_report_that_stores_nothing_gives_the_machines_turn_back() {
    let app = App::new();
    let post = |key: &str, load: f64| {
        super::Req::write(muster_api::Method::Post, "/machines", &report(load))
            .key(key)
            .debian("debian:muster-host")
    };
    let loads = |list: &Value| -> Vec<f64> {
        list["machines"][0]["samples"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["load"].as_f64().unwrap())
            .collect()
    };
    app.send(post("\"first\"", 1.0))
        .await
        .expect(StatusCode::OK);

    // Past the gap, a retry of the first is answered from its record, and the same key
    // with another body is refused: neither stores a sample.
    app.advance(SignedDuration::from_secs(31));
    let retry = app.send(post("\"first\"", 1.0)).await;
    retry.expect(StatusCode::OK);
    assert_eq!(retry.json()["samples"][0]["load"], 1.0);
    let reused = app.send(post("\"first\"", 5.0)).await;
    assert!(!reused.status.is_success(), "{}", reused.status);

    // So the next report, a second later, is written.
    app.advance(SignedDuration::from_secs(1));
    let next = app.send(post(&app.fresh_key(), 2.0)).await;
    next.expect(StatusCode::OK);
    assert_eq!(next.json()["samples"][0]["load"], 2.0);
    let list = app.get("/machines").await.json();
    assert_eq!(loads(&list), [1.0, 2.0], "{list}");
}

/// Two reports of one machine at once: one sample is kept, and both are answered with it.
#[tokio::test]
async fn two_reports_of_one_machine_at_once_keep_one_sample() {
    let app = App::new();
    let post = |load: f64| {
        super::Req::write(muster_api::Method::Post, "/machines", &report(load))
            .key(&app.fresh_key())
            .debian("debian:muster-host")
    };
    let (a, b) = tokio::join!(app.send(post(1.0)), app.send(post(2.0)));
    a.expect(StatusCode::OK);
    b.expect(StatusCode::OK);
    assert_eq!(a.json(), b.json());
    let list = app.get("/machines").await.json();
    assert_eq!(
        list["machines"][0]["samples"].as_array().unwrap().len(),
        1,
        "{list}"
    );
}

#[tokio::test]
async fn a_machine_reports_for_itself_and_every_machine_is_listed_by_machine_then_time() {
    let app = App::new();
    let post = |agent: &'static str, body: Value| {
        let req =
            super::Req::write(muster_api::Method::Post, "/machines", &body).key(&app.fresh_key());
        if agent.starts_with("debian:") {
            req.debian(agent)
        } else {
            req.agent(agent)
        }
    };
    // The machine is the token's, and the time musterd's: the body names neither.
    let reply = app.send(post("debian:muster-host", report(2.5))).await;
    reply.expect(StatusCode::OK);
    let kept = reply.json();
    assert_eq!(kept["machine"], "debian");
    assert_eq!(kept["samples"].as_array().unwrap().len(), 1);
    let at: jiff::Timestamp = kept["samples"][0]["at"].as_str().unwrap().parse().unwrap();
    assert!(
        at >= t0() && at < t0() + SignedDuration::from_secs(1),
        "musterd's clock: {at}"
    );
    assert_eq!(kept["samples"][0]["load"], 2.5);
    app.advance(SignedDuration::from_mins(1));
    let mac = json!({
        "cpus": 11, "load": 3, "memory_total_mib": 18432, "memory_available_mib": 9000,
        "memory_level": "warn", "swap_total_mib": 3072, "swap_used_mib": 2465,
        "disk_total_mib": 471_482, "disk_free_mib": 60054
    });
    app.send(post("mac:muster-host", mac))
        .await
        .expect(StatusCode::OK);
    app.advance(SignedDuration::from_mins(1));
    app.send(post("debian:muster-host", report(4.0)))
        .await
        .expect(StatusCode::OK);

    let list = app.get("/machines").await.json();
    let machines = list["machines"].as_array().unwrap();
    assert_eq!(machines.len(), 2, "{list}");
    assert_eq!(machines[0]["machine"], "debian");
    let loads: Vec<f64> = machines[0]["samples"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["load"].as_f64().unwrap())
        .collect();
    assert_eq!(loads, [2.5, 4.0], "oldest first");
    let mac = &machines[1]["samples"][0];
    assert_eq!(machines[1]["machine"], "mac");
    assert_eq!(mac["memory_level"], "warn");
    assert!(mac.get("cpu_pressure").is_none(), "absent, not null: {mac}");
    assert_eq!(mac["gpus"], json!([]));

    // `since` narrows the range, inclusive.
    let since = mac["at"].as_str().unwrap();
    let narrow = app.get(&format!("/machines?since={since}")).await.json();
    assert_eq!(
        narrow["machines"][0]["samples"].as_array().unwrap().len(),
        1
    );
    assert_eq!(narrow["machines"][1]["machine"], "mac");

    // Six hours on, nothing older than six hours is listed, even before the cleanup.
    app.advance(SignedDuration::from_secs(6 * 3600 - 30));
    let late = app.get("/machines?since=2026-01-01T00:00:00Z").await.json();
    assert_eq!(
        late["machines"],
        json!([{"machine": "debian", "samples": [narrow["machines"][0]["samples"][0]]}]),
        "only debian's last sample is within six hours"
    );
}

#[tokio::test]
async fn a_report_with_a_figure_that_cant_be_one_or_an_unknown_field_is_refused() {
    let app = App::new();
    for (body, says) in [
        (
            {
                let mut b = report(1.0);
                b["cpus"] = json!(0);
                b
            },
            "cpus must be at least 1",
        ),
        (
            {
                let mut b = report(1.0);
                b["cpu_pressure"] = json!(120.0);
                b
            },
            "cpu_pressure must be at most 100 percent",
        ),
        (
            {
                let mut b = report(1.0);
                b["swap_used_mib"] = json!(9000);
                b
            },
            "swap_used_mib is larger than swap_total_mib",
        ),
        (
            // Over the API's int64: bad input, never a database that seems down.
            {
                let mut b = report(1.0);
                b["disk_total_mib"] = json!(9_223_372_036_854_775_808_u64);
                b
            },
            "disk_total_mib must be at most 9223372036854775807 MiB",
        ),
        (
            {
                let mut b = report(1.0);
                b["processes"] = json!(["cargo build"]);
                b
            },
            "unknown field `processes`",
        ),
        (
            {
                let mut b = report(1.0);
                b["gpus"][0]["name"] = json!("RTX 3070");
                b
            },
            "unknown field `name`",
        ),
    ] {
        let reply = app.post("/machines", &body).await;
        let problem = reply.expect_problem(ExitCode::BadInput);
        assert!(
            problem.detail().contains(says),
            "{says}: {}",
            problem.detail()
        );
    }
    // Nothing was kept.
    let list = app.get("/machines").await.json();
    assert_eq!(list["machines"], json!([]));
}

/// Pages are cut by their tasks' text as well as by a count (GitHub #393): four tasks of
/// 1.5 MiB make a page of three (the third takes it past 4 MiB), with `next`, then one; `ready`
/// and `search` list the same three of their limit of 20.
#[tokio::test]
async fn large_tasks_make_shorter_pages() {
    let app = App::new();
    app.project().await;
    let body = "relay ".repeat(1536 * 1024 / 6);
    for n in 1..=4 {
        app.post(
            "/tasks",
            &json!({"project": "uwb", "title": format!("big {n}"), "body": body}),
        )
        .await
        .expect(StatusCode::CREATED);
    }
    let first = app.get("/tasks").await.json();
    assert_eq!(ids(&first), ["uwb-1", "uwb-2", "uwb-3"]);
    assert_eq!(first["next"], "uwb-3");
    let rest = app.get("/tasks?after=uwb-3").await.json();
    assert_eq!(ids(&rest), ["uwb-4"]);
    assert_eq!(rest.get("next"), None);
    // A limit under the cut is still the limit, with `next`.
    let two = app.get("/tasks?limit=2").await.json();
    assert_eq!(ids(&two), ["uwb-1", "uwb-2"]);
    assert_eq!(two["next"], "uwb-2");
    assert_eq!(ids(&app.get("/ready").await.json()).len(), 3);
    let hits = app.get("/search?q=relay&project=uwb").await.json();
    assert_eq!(hits["hits"].as_array().unwrap().len(), 3);
}

/// `show`'s notes and events come in pages (GitHub #443): each is cut at its own limit and at
/// 4 MiB of its own text, and its `next` continues it until there is none.
#[tokio::test]
async fn show_pages_a_tasks_notes_and_events() {
    let app = App::new();
    app.project().await;
    let task = app.task("noted").await;
    let body = "relay ".repeat(1536 * 1024 / 6);
    for n in 1..=4 {
        app.post(
            &format!("/tasks/{task}/notes"),
            &json!({"kind": "progress", "body": format!("{n} {body}")}),
        )
        .await
        .expect(StatusCode::CREATED);
    }
    let numbers = |page: &Value| -> Vec<String> {
        page["notes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["body"].as_str().unwrap()[..1].to_owned())
            .collect()
    };
    // Three notes of 1.5 MiB take a page past 4 MiB. The events, small, all fit in one.
    let first = app
        .get(&format!("/tasks/{task}?notes=true&events=true"))
        .await
        .json();
    assert_eq!(numbers(&first), ["1", "2", "3"]);
    assert_eq!(first["events"].as_array().unwrap().len(), 5);
    assert_eq!(first.get("events_next"), None);
    let next = first["notes_next"].as_str().unwrap();
    let rest = app
        .get(&format!("/tasks/{task}?notes=true&notes_after={next}"))
        .await
        .json();
    assert_eq!(numbers(&rest), ["4"]);
    assert_eq!(rest.get("notes_next"), None);
    assert!(rest.get("events").is_none());

    // Events by count, two a page, to the end.
    let mut verbs = Vec::new();
    let mut after = String::new();
    for size in [2, 2, 1] {
        let page = app
            .get(&format!("/tasks/{task}?events=true&events_limit=2{after}"))
            .await
            .json();
        let events = page["events"].as_array().unwrap();
        assert_eq!(events.len(), size);
        verbs.extend(
            events
                .iter()
                .map(|e| e["verb"].as_str().unwrap().to_owned()),
        );
        match page.get("events_next") {
            Some(next) => after = format!("&events_after={}", next.as_str().unwrap()),
            None => assert_eq!(size, 1, "only the last page has no next"),
        }
    }
    assert_eq!(
        verbs,
        [
            "created",
            "note_added",
            "note_added",
            "note_added",
            "note_added"
        ]
    );
    let one = app
        .get(&format!("/tasks/{task}?notes=true&notes_limit=1"))
        .await
        .json();
    assert_eq!(numbers(&one), ["1"]);
    assert!(one["notes_next"].is_string());
    app.get(&format!("/tasks/{task}?notes=true&notes_limit=500"))
        .await
        .expect(StatusCode::OK);

    for bad in [
        "notes=true&notes_limit=501",
        "events=true&events_limit=501",
        "notes=true&notes_limit=0",
        "notes=true&notes_after=x",
        "events=true&events_after=1",
        "notes_limit=1",
        "events_after=1.0",
        "notes=true&events_limit=1",
    ] {
        app.get(&format!("/tasks/{task}?{bad}"))
            .await
            .expect_problem(ExitCode::BadInput);
    }
}
