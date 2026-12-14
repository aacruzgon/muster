//! A `muster` CLI older than the server supports is refused before anything is read or
//! written; a client that gives no version isn't judged.

use axum::http::StatusCode;
use muster_api::Method;
use muster_core::ExitCode;
use serde_json::json;

use super::{App, Req, agent};
use crate::MIN_CLI_VERSION;

const OLD: &str = "0.1.0";

/// A request from a `muster` of `version`.
fn cli(req: Req, version: &str) -> Req {
    req.header("muster-cli-version", version)
}

#[tokio::test]
async fn an_old_clis_write_is_refused_and_nothing_is_written() {
    let app = App::new();
    app.project().await;
    let task = app.task("first").await;
    let before = app.get(&format!("/tasks/{task}?events=true")).await.json();
    let writes = app.store.request_count();

    for (path, body) in [
        (format!("/tasks/{task}/claim"), json!({})),
        ("/claims".to_owned(), json!({})),
        (
            "/tasks".to_owned(),
            json!({"project": "uwb", "title": "made by an old CLI"}),
        ),
        (
            format!("/tasks/{task}/notes"),
            json!({"kind": "progress", "body": "x"}),
        ),
    ] {
        let req = Req::write(Method::Post, &path, &body)
            .agent("mac:old")
            .key(&app.fresh_key());
        let reply = app.send(cli(req, OLD)).await;
        reply.expect(StatusCode::UPGRADE_REQUIRED);
        let problem = reply.expect_problem(ExitCode::VersionMismatch);
        assert_eq!(
            problem.detail(),
            format!("the server needs CLI {MIN_CLI_VERSION} or newer, and this is {OLD}"),
            "{path}"
        );
        assert_eq!(
            reply.headers["muster-min-cli-version"], MIN_CLI_VERSION,
            "{path}"
        );
    }

    assert_eq!(app.store.request_count(), writes);
    assert!(app.store.agent(&agent("mac:old")).is_none());
    let after = app.get(&format!("/tasks/{task}?events=true")).await.json();
    assert_eq!(after, before);
    let tasks = app.get("/tasks").await.json();
    assert_eq!(tasks["tasks"].as_array().unwrap().len(), 1, "{tasks}");
}

#[tokio::test]
async fn an_old_clis_read_is_refused_and_doesnt_record_its_agent() {
    let app = App::new();
    for path in ["/ready", "/tasks", "/status", "/nowhere"] {
        let reply = app
            .send(cli(Req::get(path).agent("mac:old"), "0.1.9-rc.1"))
            .await;
        reply.expect(StatusCode::UPGRADE_REQUIRED);
    }
    assert!(app.store.agent(&agent("mac:old")).is_none());
}

#[tokio::test]
async fn a_client_that_isnt_an_old_cli_is_served() {
    let app = App::new();
    // curl, a script or a generated client sends no version.
    app.get("/tasks").await.expect(StatusCode::OK);
    for version in [MIN_CLI_VERSION, "99.0.0", "", "dev", "curl/8.5.0"] {
        let reply = app.send(cli(Req::get("/tasks"), version)).await;
        assert_eq!(reply.status, StatusCode::OK, "{version:?}");
    }
}

#[tokio::test]
async fn an_unauthorized_old_cli_is_told_only_that() {
    let app = App::new();
    let mut req = cli(Req::get("/tasks"), OLD);
    req.token = Some("wrong");
    app.send(req).await.expect(StatusCode::UNAUTHORIZED);
}
