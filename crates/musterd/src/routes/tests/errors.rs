//! The documented errors, with their exit codes, statuses and headers.

use axum::http::{StatusCode, header};
use muster_api::Method;
use muster_core::{ExitCode, TaskId};
use muster_store::{Missing, StoreError};
use serde_json::json;

use super::{App, Req, id};
use crate::ClockState;
use crate::error::ApiError;

#[tokio::test]
async fn not_found_is_404_exit_2_and_names_the_task() {
    let app = App::new();
    app.project().await;
    for (method, path, body) in [
        (Method::Post, "/tasks/uwb-9/claim", json!({})),
        (
            Method::Post,
            "/tasks/uwb-9/renew",
            json!({"token": "00".repeat(32)}),
        ),
        (
            Method::Post,
            "/tasks/uwb-9/release",
            json!({"token": "00".repeat(32)}),
        ),
        (
            Method::Post,
            "/tasks/uwb-9/close",
            json!({"outcome": "wontfix"}),
        ),
        (
            Method::Post,
            "/tasks/uwb-9/block",
            json!({"on": "person", "reason": "x"}),
        ),
        (Method::Post, "/tasks/uwb-9/unblock", json!({})),
        (Method::Post, "/tasks/uwb-9/reopen", json!({"why": "x"})),
        (Method::Post, "/tasks/uwb-9/defer", json!({"until": null})),
        (
            Method::Post,
            "/tasks/uwb-9/notes",
            json!({"kind": "progress", "body": "x"}),
        ),
        (
            Method::Post,
            "/tasks/uwb-9/links",
            json!({"kind": "blocks", "to": "uwb-8"}),
        ),
        (Method::Patch, "/tasks/uwb-9", json!({"title": "x"})),
    ] {
        let reply = app
            .send(Req::write(method, path, &body).key(&app.fresh_key()))
            .await;
        assert_eq!(
            reply.status,
            StatusCode::NOT_FOUND,
            "{path}: {}",
            reply.text()
        );
        let problem = reply.expect_problem(ExitCode::NotFound);
        assert_eq!(problem.task(), Some(&id("uwb-9")), "{path}");
    }
    app.post("/tasks", &json!({"project": "nope", "title": "x"}))
        .await
        .expect_problem(ExitCode::NotFound);
    app.post(
        "/projects/nope/repos",
        &json!({"repo": {"by": "remote", "url": "git@host:o/u.git"}}),
    )
    .await
    .expect_problem(ExitCode::NotFound);
    app.delete("/tasks/uwb-1/links/blocks/uwb-2")
        .await
        .expect_problem(ExitCode::NotFound);
    app.get("/nowhere").await.expect_problem(ExitCode::NotFound);
}

#[tokio::test]
async fn a_task_another_agent_holds_is_already_claimed_exit_3_naming_the_holder() {
    let app = App::new();
    app.project().await;
    let task = app.task("Contested").await;
    app.claim("mac:holder", &task).await;
    let reply = app
        .send(
            Req::write(Method::Post, &format!("/tasks/{task}/claim"), &json!({}))
                .agent("mac:rival")
                .key("\"c1\""),
        )
        .await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    let problem = reply.expect_problem(ExitCode::AlreadyClaimed);
    assert!(
        problem.detail().contains("mac:holder"),
        "{}",
        problem.detail()
    );
    // So is a close or a block without the token, and a rejected edit.
    for (path, body) in [
        ("close", json!({"outcome": "wontfix"})),
        ("block", json!({"on": "person", "reason": "x"})),
    ] {
        let reply = app
            .send(
                Req::write(Method::Post, &format!("/tasks/{task}/{path}"), &body)
                    .agent("mac:rival")
                    .key(&app.fresh_key()),
            )
            .await;
        reply.expect_problem(ExitCode::AlreadyClaimed);
    }
}

#[tokio::test]
async fn a_stale_or_wrong_token_is_lease_lost_exit_4() {
    let app = App::new();
    app.project().await;
    let task = app.task("Work").await;
    let token = app.claim("mac:w1", &task).await;
    let wrong = "ab".repeat(32);
    for (path, body) in [
        ("renew", json!({"token": wrong})),
        ("release", json!({"token": wrong})),
        ("close", json!({"token": wrong, "outcome": "done"})),
        (
            "block",
            json!({"token": wrong, "on": "person", "reason": "x"}),
        ),
    ] {
        let reply = app.post(&format!("/tasks/{task}/{path}"), &body).await;
        assert_eq!(
            reply.status,
            StatusCode::CONFLICT,
            "{path}: {}",
            reply.text()
        );
        let problem = reply.expect_problem(ExitCode::LeaseLost);
        // The token a client sent comes back in no answer.
        assert!(!reply.text().contains(&wrong), "{path}");
        assert!(!reply.text().contains(&token), "{path}");
        drop(problem);
    }
    // After a release, the token is dead.
    app.post(&format!("/tasks/{task}/release"), &json!({"token": token}))
        .await
        .expect(StatusCode::OK);
    app.post(&format!("/tasks/{task}/renew"), &json!({"token": token}))
        .await
        .expect_problem(ExitCode::LeaseLost);
}

#[tokio::test]
async fn an_expired_lease_is_revived_by_its_holder_and_taken_by_another() {
    let app = App::new();
    app.project().await;
    let task = app.task("Work").await;
    let token = app.claim("mac:w1", &task).await;
    app.advance(jiff::SignedDuration::from_mins(16));
    // Nobody has claimed it since, so its holder renews, even past the lease's end.
    let renewed = app
        .post(&format!("/tasks/{task}/renew"), &json!({"token": token}))
        .await;
    renewed.expect(StatusCode::OK);
    assert_eq!(renewed.json()["mode"], "extended");
    app.advance(jiff::SignedDuration::from_mins(16));
    let rival = app
        .send(
            Req::write(Method::Post, &format!("/tasks/{task}/claim"), &json!({}))
                .agent("mac:w2")
                .key("\"t1\""),
        )
        .await;
    rival.expect(StatusCode::OK);
    assert_eq!(rival.json()["mode"], "take_over_expired");
    app.post(&format!("/tasks/{task}/renew"), &json!({"token": token}))
        .await
        .expect_problem(ExitCode::LeaseLost);
}

#[tokio::test]
async fn refused_rules_are_422_exit_1() {
    let app = App::new();
    app.project().await;
    let (a, b) = (app.task("a").await, app.task("b").await);
    app.post(
        &format!("/tasks/{a}/links"),
        &json!({"kind": "blocks", "to": b.to_string()}),
    )
    .await
    .expect(StatusCode::CREATED);
    // A cycle, a repeated edge, a task joined to itself, a second parent.
    for (from, kind, to) in [
        (&b, "blocks", &a),
        (&a, "blocks", &b),
        (&a, "relates_to", &a),
    ] {
        let reply = app
            .post(
                &format!("/tasks/{from}/links"),
                &json!({"kind": kind, "to": to.to_string()}),
            )
            .await;
        assert_eq!(
            reply.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{kind} {from} {to}"
        );
        reply.expect_problem(ExitCode::BadInput);
    }
    // A project that exists.
    app.post("/projects", &json!({"key": "uwb", "name": "again"}))
        .await
        .expect_problem(ExitCode::BadInput);
    // Done needs a claim; a token with --force; a task that isn't ready to claim.
    app.post(&format!("/tasks/{a}/close"), &json!({"outcome": "done"}))
        .await
        .expect_problem(ExitCode::BadInput);
    let both = app
        .post(
            &format!("/tasks/{a}/close"),
            &json!({"token": "ab".repeat(32), "force": true, "outcome": "wontfix"}),
        )
        .await;
    both.expect_problem(ExitCode::BadInput);
    app.post(&format!("/tasks/{b}/claim"), &json!({}))
        .await
        .expect_problem(ExitCode::BadInput);
    // Unblocking an open task, reopening one that isn't closed.
    app.post(&format!("/tasks/{a}/unblock"), &json!({}))
        .await
        .expect_problem(ExitCode::BadInput);
    app.post(&format!("/tasks/{a}/reopen"), &json!({"why": "x"}))
        .await
        .expect_problem(ExitCode::BadInput);
}

#[tokio::test]
async fn duplicate_of_requires_a_duplicate_outcome_even_with_force() {
    let app = App::new();
    app.project().await;
    let (a, b) = (app.task("a").await, app.task("b").await);
    let path = format!("/tasks/{a}/close");
    for outcome in ["done", "superseded", "wontfix"] {
        app.post(
            &path,
            &json!({"outcome": outcome, "force": true, "duplicate_of": b}),
        )
        .await
        .expect_problem(ExitCode::BadInput);
    }
    app.post(&path, &json!({"duplicate_of": b}))
        .await
        .expect_problem(ExitCode::BadInput);
    app.post(&path, &json!({"outcome": "duplicate", "duplicate_of": b}))
        .await
        .expect(StatusCode::OK);
}

#[tokio::test]
async fn a_force_and_a_token_together_are_refused_by_block_too() {
    let app = App::new();
    app.project().await;
    let task = app.task("a").await;
    app.post(
        &format!("/tasks/{task}/block"),
        &json!({"token": "ab".repeat(32), "force": true, "on": "person", "reason": "x"}),
    )
    .await
    .expect_problem(ExitCode::BadInput);
}

#[tokio::test]
async fn a_busy_store_answers_503_with_retry_after_and_writes_stop_while_the_clock_is_behind() {
    let app = App::new();
    app.project().await;
    app.state.vitals().set_clock(ClockState::BehindFeed);
    let refused = app
        .post("/tasks", &json!({"project": "uwb", "title": "refused"}))
        .await;
    assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(refused.headers[header::RETRY_AFTER], "1");
    refused.expect_problem(ExitCode::Busy);
    // Nothing was written; reads still answer.
    app.state.vitals().set_clock(ClockState::InStep);
    assert_eq!(app.get("/tasks").await.json()["tasks"], json!([]));
    app.state.vitals().set_clock(ClockState::BehindFeed);
    app.get("/tasks").await.expect(StatusCode::OK);
    app.state.vitals().set_clock(ClockState::InStep);
    app.post("/tasks", &json!({"project": "uwb", "title": "accepted"}))
        .await
        .expect(StatusCode::CREATED);
}

/// The store's own table pairs each error with its exit code; here each reaches the wire as
/// the problem for that code, with the status and, for busy, the header.
#[tokio::test]
async fn every_store_error_reaches_the_wire_as_its_documented_problem() {
    use muster_core::{InvariantViolation, LeaseLost, NotReady, RuleViolation};
    let task: TaskId = id("uwb-1");
    let errors = [
        StoreError::NotFound(Missing::Task(task)),
        StoreError::Rule(RuleViolation::DoneNeedsClaim),
        StoreError::AlreadyClaimed {
            holder: "mac:w1".parse().unwrap(),
        },
        StoreError::LeaseLost(LeaseLost::Released),
        StoreError::NotReady(NotReady::Blocked),
        StoreError::NotReady(NotReady::Inconsistent),
        StoreError::TokenRequired,
        StoreError::ForceNotAllowed,
        StoreError::TokenAndForce,
        StoreError::DuplicateWithoutEdge,
        StoreError::DuplicateOutcome,
        StoreError::DuplicateTarget {
            target: id("uwb-1"),
            original: id("uwb-2"),
        },
        StoreError::DuplicateTargetWithoutEdge(id("uwb-1")),
        StoreError::DuplicateCycle,
        StoreError::DuplicateEdgeKept,
        StoreError::ProjectExists("uwb".parse().unwrap()),
        StoreError::LinkExists,
        StoreError::Cycle,
        StoreError::SecondParent,
        StoreError::Busy,
        StoreError::KeyReused,
        StoreError::Invariant(InvariantViolation::StatusAndClaim),
        StoreError::Unavailable("connection refused".into()),
    ];
    for error in errors {
        let want = error.exit_code();
        let shown = error.to_string();
        let response = axum::response::IntoResponse::into_response(ApiError::from(error));
        let (parts, body) = response.into_parts();
        let bytes = http_body_util::BodyExt::collect(body)
            .await
            .unwrap()
            .to_bytes();
        let problem: muster_api::Problem = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(problem.code(), want, "{shown}");
        assert_eq!(parts.status.as_u16(), problem.status(), "{shown}");
        assert_eq!(
            parts.headers.contains_key(header::RETRY_AFTER),
            want == ExitCode::Busy,
            "{shown}"
        );
    }
}

#[tokio::test]
async fn an_agent_isnt_recorded_while_the_clock_is_behind_the_feed() {
    let app = App::new();
    app.state.vitals().set_clock(ClockState::BehindFeed);
    app.send(Req::get("/projects").agent("mac:early"))
        .await
        .expect(StatusCode::OK);
    assert!(app.store.agent(&"mac:early".parse().unwrap()).is_none());
    app.state.vitals().set_clock(ClockState::InStep);
    app.send(Req::get("/projects").agent("mac:early"))
        .await
        .expect(StatusCode::OK);
    assert!(app.store.agent(&"mac:early".parse().unwrap()).is_some());
}
