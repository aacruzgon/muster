//! File semantics through the authenticated router, with the same store API as production.

use core::num::NonZeroU32;
use std::time::Duration;

use super::{App, Req, agent, config, id};
use axum::http::StatusCode;
use muster_api::Method;
use muster_core::{ExitCode, SearchText};
use muster_store::Store;
use serde_json::json;

const EXPORT: &str = include_str!("../../../../../tests/golden/export.jsonl");

fn request(app: &App, body: &str) -> Req {
    Req::new(Method::Post, "/import")
        .key(&app.fresh_key())
        .raw(body)
        .header("content-type", "application/x-ndjson")
}

#[tokio::test]
async fn imported_tasks_are_searchable_without_waiting_for_the_feed() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config();
    config.search_index = Some(dir.path().join("search"));
    let app = App::with_config(config);
    let search = app.state.search();
    search.set_poll(Duration::from_secs(3600));
    let keeper = tokio::spawn(crate::search_index::run(app.state.clone()));

    tokio::time::timeout(Duration::from_secs(30), search.wait_ready())
        .await
        .expect("the empty index is ready in time")
        .unwrap();
    app.send(request(&app, EXPORT)).await.expect(StatusCode::OK);

    // The route asked for a build: searches are answered that the index is building until
    // the new one serves.
    let index = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(index) = search.fresh().await {
                return index;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the index is built with the import in time");
    for (word, task) in [("relay", "uwb-1"), ("filter", "uwb-2"), ("frames", "uwb-1")] {
        let hits = index
            .search(None, &SearchText::new(word).unwrap(), NonZeroU32::MAX)
            .unwrap();
        assert_eq!(hits.len(), 1, "{word}: {hits:?}");
        assert_eq!(hits[0].task, id(task));
    }
    keeper.abort();
    let _ = keeper.await;
}

#[tokio::test]
async fn import_replays_a_key_and_releases_claims_without_reusing_an_epoch() {
    let app = App::new();
    let backwards = EXPORT.lines().rev().collect::<Vec<_>>().join("\n");
    let req = request(&app, &backwards);
    let first = app.send(req.clone()).await;
    first.expect(StatusCode::OK);
    assert_eq!(
        first.json(),
        json!({"tasks":2,"links":1,"notes":1,"skipped_links":[]})
    );
    // The import asks for a build of the search index, and hands over no task.
    assert_eq!(app.state.search().asked(), (vec![], 1));
    let replay = app.send(req.clone().raw(&format!("{backwards}\n"))).await;
    assert_eq!(replay.bytes, first.bytes);
    // A replay asks again: it can answer before the first request asked.
    assert_eq!(app.state.search().asked(), (vec![], 1), "the replay");
    app.send(req.raw(EXPORT))
        .await
        .expect_problem(ExitCode::BadInput);
    assert_eq!(app.state.search().asked(), (vec![], 0));
    let task = app.store.task(&id("uwb-1")).await.unwrap();
    assert_eq!(task.status(), muster_core::Status::Open);
    assert!(task.claim().is_none() && task.last_claim().is_none());
    assert_eq!(task.claim_epoch().get(), 1);
    assert_eq!(
        app.store.notes(&task.id).await.unwrap()[0].author,
        agent("mac:human")
    );
    let events = app.store.events(&task.id).await.unwrap();
    assert_eq!(events.len(), 3);
    assert!(
        events
            .iter()
            .all(|e| e.after.as_ref().unwrap()["imported"] == true)
    );
    assert_eq!(events[0].after.as_ref().unwrap()["status"], "open");
    assert_eq!(events[0].after.as_ref().unwrap()["claim_epoch"], 1);
    app.claim("mac:other", &task.id).await;
    assert_eq!(
        app.store.task(&task.id).await.unwrap().claim_epoch().get(),
        2
    );
    assert_eq!(app.task("next").await, id("uwb-3"));
}

#[tokio::test]
async fn import_rejects_an_existing_empty_project_and_bad_lines_without_partial_writes() {
    let app = App::new();
    app.project().await;
    let project = EXPORT.lines().next().unwrap();
    let other = project.replace("uwb", "web");
    let refused = app
        .send(request(&app, &format!("{other}\n{project}")))
        .await;
    assert!(
        refused
            .expect_problem(ExitCode::BadInput)
            .detail()
            .contains("line 2: project uwb")
    );
    assert_eq!(app.store.projects().await.unwrap().len(), 1);
    let app = App::new();
    for (file, line) in [
        (format!("{EXPORT}garbage"), 6),
        (EXPORT.replace("\"finding\"", "\"unknown\""), 5),
        (EXPORT.replace("\"to\":\"uwb-2\"", "\"to\":\"uwb-9\""), 4),
        (EXPORT.replace("\"next_number\":3", "\"next_number\":2"), 3),
        (format!("{EXPORT}{}", EXPORT.lines().nth(1).unwrap()), 6),
        (
            format!(
                "{EXPORT}{}",
                json!({"record":"link","kind":"blocks","from":"uwb-2","to":"uwb-1"})
            ),
            6,
        ),
        (
            // Neither end is in the file's projects, so no export holds this line.
            format!(
                "{EXPORT}{}",
                json!({"record":"link","kind":"blocks","from":"web-1","to":"web-2"})
            ),
            6,
        ),
        (
            // The third edge closes the cycle, not the one after it.
            EXPORT.replace("\"next_number\":3", "\"next_number\":9")
                + &[
                    EXPORT.lines().nth(1).unwrap().replace("uwb-1", "uwb-3"),
                    json!({"record":"link","kind":"parent_of","from":"uwb-2","to":"uwb-3"})
                        .to_string(),
                    json!({"record":"link","kind":"parent_of","from":"uwb-3","to":"uwb-1"})
                        .to_string(),
                    json!({"record":"link","kind":"parent_of","from":"uwb-1","to":"uwb-2"})
                        .to_string(),
                    json!({"record":"link","kind":"relates_to","from":"uwb-1","to":"uwb-2"})
                        .to_string(),
                ]
                .join("\n"),
            9,
        ),
        (
            // The second parent is refused, at its own line.
            EXPORT.replace("\"next_number\":3", "\"next_number\":9")
                + &[
                    EXPORT.lines().nth(1).unwrap().replace("uwb-1", "uwb-3"),
                    json!({"record":"link","kind":"parent_of","from":"uwb-1","to":"uwb-2"})
                        .to_string(),
                    json!({"record":"link","kind":"parent_of","from":"uwb-3","to":"uwb-2"})
                        .to_string(),
                ]
                .join("\n"),
            8,
        ),
    ] {
        let problem = app
            .send(request(&app, &file))
            .await
            .expect_problem(ExitCode::BadInput);
        assert!(
            problem.detail().contains(&format!("line {line}:")),
            "{problem:?}"
        );
        assert_eq!(app.store.projects().await.unwrap(), []);
    }
}

#[tokio::test]
async fn import_skips_missing_external_links_and_adds_them_with_the_other_project() {
    let app = App::new();
    let crossing = json!({"record":"link","kind":"duplicates","from":"uwb-2","to":"web-1"});
    let first = EXPORT.replace(
        "\"status\":\"open\"",
        "\"status\":\"closed\",\"outcome\":\"duplicate\"",
    );
    let body = format!("{first}{crossing}\n{crossing}");
    let report = app.send(request(&app, &body)).await;
    report.expect(StatusCode::OK);
    assert_eq!(
        report.json()["skipped_links"],
        json!([{"from":"uwb-2","kind":"duplicates","to":"web-1"}])
    );
    let second = format!("{}{crossing}\n{crossing}", EXPORT.replace("uwb", "web"));
    let report = app.send(request(&app, &second)).await;
    report.expect(StatusCode::OK);
    assert_eq!(
        report.json(),
        json!({"tasks":2,"links":2,"notes":1,"skipped_links":[]})
    );
    for (task, rev) in [("uwb-2", 3), ("web-1", 5)] {
        assert_eq!(app.store.task(&id(task)).await.unwrap().rev.get(), rev);
    }
}

#[tokio::test]
async fn import_caps_the_decompressed_file() {
    let app = App::new();
    let huge = vec![b' '; muster_api::MAX_IMPORT_BYTES + 1];
    let compressed = zstd::bulk::compress(&huge, 0).unwrap();
    let req = request(&app, "")
        .bytes(compressed)
        .header("content-encoding", "zstd");
    app.send(req).await.expect(StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(app.store.projects().await.unwrap(), []);
}

#[tokio::test]
async fn import_caps_the_number_of_tasks_before_writing() {
    let app = App::new();
    let line = EXPORT.lines().nth(2).unwrap();
    let file = format!("{line}\n").repeat(10_001);
    let refused = app.send(request(&app, &file)).await;
    let problem = refused.expect_problem(ExitCode::BadInput);
    assert!(problem.detail().contains("line 10001:"), "{problem:?}");
}

#[tokio::test]
async fn import_caps_the_events_of_one_commit() {
    let app = App::new();
    let note = EXPORT.lines().nth(4).unwrap();
    let file = format!("{note}\n").repeat(30_001);
    let refused = app.send(request(&app, &file)).await;
    let problem = refused.expect_problem(ExitCode::BadInput);
    assert!(problem.detail().contains("line 30001:"), "{problem:?}");
}

#[tokio::test]
async fn import_counts_two_history_entries_for_each_link() {
    let app = App::new();
    let link = EXPORT.lines().nth(3).unwrap();
    let file = format!("{link}\n").repeat(15_001);
    let refused = app.send(request(&app, &file)).await;
    let problem = refused.expect_problem(ExitCode::BadInput);
    assert!(
        problem.detail().contains("line 15001:") && problem.detail().contains("history"),
        "{problem:?}"
    );
}
