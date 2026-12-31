//! `GET /v1/search` through the search index `musterd` keeps (docs/search-index.md): what the
//! routes write is found by the next search, an unknown project is still 404, a search while
//! the index builds is 503 (exit 6) saying so, and search text past the caps is bad input.
//! Each test that searches proves the index answered: a task written to the store alone, which
//! no route handed over and no read of the feed brings, is found by the store's search and not
//! by the route's.

use core::num::NonZeroU32;
use std::collections::BTreeSet;
use std::time::Duration;

use axum::http::StatusCode;
use muster_core::{ExitCode, IdempotencyKey, Priority, SearchText, Task, TaskKind, Title};
use muster_store::{NewTask, RequestHash, Store as _, StoredResponse, WriteContext};
use serde_json::json;

use super::{App, config_with};
use crate::search_index;

/// An app whose `musterd` keeps an index in a directory of its own; the keeper runs when
/// `keeper` is set.
pub(super) async fn indexed(keeper: bool) -> (App, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let line = format!(
        "search_index = \"{}\"\n",
        dir.path().join("search").display()
    );
    let app = App::with_config(config_with(&line));
    app.project().await;
    if keeper {
        // The keeper never reads the feed: what the index holds comes from the routes alone.
        app.state.search().set_poll(Duration::from_secs(3600));
        app.state.search().set_lookup(Duration::from_secs(30));
        drop(tokio::spawn(search_index::run(app.state.clone())));
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            app.state.search().wait_ready(),
        )
        .await
        .expect("the index is ready in time")
        .unwrap();
    }
    (app, dir)
}

/// Writes `okapi` to the store alone, and checks that the store's search finds it and the
/// route's search, in `project` or across every project, doesn't: the index answered.
async fn the_index_answers(app: &App, project: Option<&str>) {
    let new = NewTask {
        project: "uwb".parse().unwrap(),
        title: Title::new("Okapi sighting").unwrap(),
        body: String::new(),
        kind: TaskKind::Task,
        priority: Priority::DEFAULT,
        labels: BTreeSet::new(),
        acceptance: Vec::new(),
        files: Vec::new(),
        blocks: Vec::new(),
        parent: None,
    };
    let ctx = WriteContext {
        agent: "mac:w1".parse().unwrap(),
        idempotency: IdempotencyKey::new("store-alone").unwrap(),
        request_hash: RequestHash([9; 32]),
        now: app.clock.now(),
    };
    let respond = |_: &Task| StoredResponse {
        status: 201,
        content_type: "text/plain".into(),
        body: Vec::new(),
    };
    let _ = app.store.create_task(&ctx, new, &respond).await.unwrap();
    let okapi = SearchText::new("okapi").unwrap();
    assert_eq!(
        app.store
            .search(None, &okapi, NonZeroU32::MIN)
            .await
            .unwrap()
            .len(),
        1,
        "the store's search finds it"
    );
    let path = project.map_or("/search?q=okapi".to_owned(), |p| {
        format!("/search?q=okapi&project={p}")
    });
    let reply = app.get(&path).await;
    reply.expect(StatusCode::OK);
    assert_eq!(reply.json()["hits"], json!([]), "the index answered");
}

#[tokio::test]
async fn a_search_finds_what_the_routes_just_wrote_through_the_index() {
    let (app, _dir) = indexed(true).await;
    let task = app.task("Calibrate the antenna").await;
    app.post(
        &format!("/tasks/{task}/notes"),
        &json!({"kind": "finding", "body": "the antenna drifts near the pylon"}),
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
    // Found through the note alone, at once.
    let pylon = app.get("/search?q=pylon&project=uwb").await.json()["hits"].clone();
    assert_eq!(pylon[0]["task"]["id"], task.to_string(), "{pylon}");
    assert_eq!(pylon[0]["matched"], json!(["notes"]));
    // An edit too.
    app.patch(
        &format!("/tasks/{task}"),
        &json!({"title": "Calibrate the radome"}),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(
        app.get("/search?q=radome").await.json()["hits"][0]["task"]["id"],
        task.to_string()
    );
    assert_eq!(app.get("/search?q=zebra").await.json()["hits"], json!([]));
    the_index_answers(&app, None).await;
    let in_uwb = app.get("/search?q=okapi&project=uwb").await;
    assert_eq!(in_uwb.json()["hits"], json!([]), "the index answered");
}

#[tokio::test]
async fn an_unknown_project_is_still_not_found() {
    let (app, _dir) = indexed(true).await;
    app.task("Calibrate the antenna").await;
    app.get("/search?q=antenna&project=nope")
        .await
        .expect_problem(ExitCode::NotFound);
    the_index_answers(&app, Some("uwb")).await;
}

#[tokio::test]
async fn a_search_while_the_index_builds_is_unavailable_and_says_so() {
    let (app, _dir) = indexed(false).await;
    let reply = app.get("/search?q=antenna").await;
    reply.expect_problem(ExitCode::Unreachable);
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    let detail = reply.json()["detail"].as_str().unwrap().to_owned();
    assert!(detail.contains("search index is building"), "{detail}");
}

#[tokio::test]
async fn search_text_past_the_caps_is_bad_input() {
    let (app, _dir) = indexed(true).await;
    let many = vec!["antenna"; muster_core::MAX_SEARCH_WORDS + 1].join("%20");
    app.get(&format!("/search?q={many}"))
        .await
        .expect_problem(ExitCode::BadInput);
    let long = "a".repeat(muster_core::MAX_SEARCH_BYTES + 1);
    app.get(&format!("/search?q={long}"))
        .await
        .expect_problem(ExitCode::BadInput);
    let most = vec!["antenna"; muster_core::MAX_SEARCH_WORDS].join("%20");
    app.get(&format!("/search?q={most}"))
        .await
        .expect(StatusCode::OK);
    the_index_answers(&app, None).await;
}
