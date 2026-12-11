//! The router and `OPERATIONS`: every operation is served, and nothing else is.

use std::collections::BTreeSet;

use axum::http::StatusCode;
use muster_api::{Method, OPERATIONS, Operation};

use super::{App, Reply, Req};
use crate::routes::SERVED_ELSEWHERE;

/// An operation's path with a plausible value for each placeholder.
fn concrete(op: &Operation) -> String {
    op.path
        .replace("{id}", "uwb-1")
        .replace("{kind}", "blocks")
        .replace("{to}", "uwb-2")
        .replace("{key}", "uwb")
}

fn served_here() -> impl Iterator<Item = &'static Operation> {
    OPERATIONS
        .iter()
        .filter(|op| !SERVED_ELSEWHERE.contains(&op.id))
}

/// Whether the router answered because no route matched: its fallbacks' own answers.
fn is_fallback(reply: &Reply) -> bool {
    matches!(
        (reply.status, reply.problem_detail().as_deref()),
        (StatusCode::NOT_FOUND, Some("no such route"))
            | (StatusCode::UNPROCESSABLE_ENTITY, Some("method not allowed"))
    )
}

fn request(path: &str, method: Method) -> Req {
    let req = Req::new(method, path).key("\"probe\"");
    if method == Method::Get {
        req
    } else {
        req.raw("{}")
    }
}

#[tokio::test]
async fn the_routers_routes_are_exactly_operations() {
    let app = App::new();
    // The operations another task serves are in the table, and those are all there are.
    for id in SERVED_ELSEWHERE {
        assert!(
            OPERATIONS.iter().any(|op| op.id == id),
            "{id} isn't in OPERATIONS"
        );
    }
    // None missing: each operation's method and path reaches a handler, not a fallback and
    // not the answer of an operation with no handler.
    for op in served_here() {
        let reply = app.send(request(&concrete(op), op.method)).await;
        assert!(!is_fallback(&reply), "{} {} isn't routed", op.id, op.path);
        assert_ne!(
            reply.problem_detail().as_deref(),
            Some("this operation has no handler"),
            "{} has no handler",
            op.id
        );
    }
    // None extra: on every path, a method the table doesn't give it is refused by the
    // router, so the router serves what the table lists and nothing else.
    let paths: BTreeSet<_> = served_here().map(|op| op.path).collect();
    for path in paths {
        let allowed: Vec<_> = served_here()
            .filter(|op| op.path == path)
            .map(|op| op.method)
            .collect();
        let op = served_here().find(|op| op.path == path).unwrap();
        let path = concrete(op);
        for method in [Method::Get, Method::Post, Method::Patch, Method::Delete] {
            if allowed.contains(&method) {
                continue;
            }
            let reply = app.send(request(&path, method)).await;
            assert!(
                is_fallback(&reply),
                "{method:?} {path} is served, and isn't in OPERATIONS: {}",
                reply.text()
            );
        }
    }
    // Nor does the router serve a path no operation has.
    for path in [
        "/tasks/uwb-1/claim/now",
        "/task",
        "/tasks/uwb-1/links/blocks",
        "/",
    ] {
        assert!(is_fallback(&app.get(path).await), "{path}");
    }
}

#[tokio::test]
async fn operations_that_share_a_path_are_all_routed() {
    let app = App::new();
    // `/tasks/{id}` is both `GET` and `PATCH`, `/tasks` both `GET` and `POST`.
    let shared: Vec<_> = served_here()
        .filter(|op| served_here().filter(|o| o.path == op.path).count() > 1)
        .map(|op| (op.id, op.method, op.path))
        .collect();
    assert!(shared.len() >= 6, "{shared:?}");
    for (id, method, path) in shared {
        let reply = app
            .send(request(
                &path.replace("{id}", "uwb-1").replace("{key}", "uwb"),
                method,
            ))
            .await;
        assert!(!is_fallback(&reply), "{id}");
    }
}

#[tokio::test]
async fn every_operation_records_the_agent_that_called_it() {
    let app = App::new();
    for (n, op) in served_here().enumerate() {
        let who = format!("mac:probe{n}");
        let mut req = request(&concrete(op), op.method).agent(&who);
        if op.method != Method::Get {
            req = req.key(&app.fresh_key());
        }
        // Whatever the answer, the agent was seen: even a request that is refused came from
        // someone.
        let _ = app.send(req).await;
        assert!(
            app.store.agent(&who.parse().unwrap()).is_some(),
            "{} didn't record its agent",
            op.id
        );
    }
}

#[tokio::test]
async fn every_write_in_the_table_needs_an_idempotency_key_and_no_read_does() {
    let app = App::new();
    app.project().await;
    // `POST /v1/import` isn't built: its body is NDJSON, not a JSON document, so it will take
    // its key in its own extractor (Phase 4), and answers "not built" until then.
    for op in served_here().filter(|op| op.id != "importTasks") {
        let mut req = Req::new(op.method, &concrete(op));
        if op.method != Method::Get {
            req = req.raw("{}");
        }
        let reply = app.send(req).await;
        let needs_key = reply
            .problem_detail()
            .is_some_and(|detail| detail.contains("Idempotency-Key"));
        assert_eq!(needs_key, op.writes(), "{} {}", op.id, op.path);
    }
}

#[tokio::test]
async fn a_request_without_the_agent_or_the_token_never_reaches_a_handler() {
    let app = App::new();
    app.project().await;
    let mut req = Req::get("/tasks");
    req.token = None;
    app.send(req)
        .await
        .expect_problem(muster_core::ExitCode::Unauthorized);
    let mut req = Req::get("/tasks");
    req.agent = None;
    app.send(req)
        .await
        .expect_problem(muster_core::ExitCode::BadInput);
    let req = Req::get("/tasks").agent("debian:w1");
    app.send(req)
        .await
        .expect_problem(muster_core::ExitCode::Unauthorized);
}

#[tokio::test]
async fn every_read_may_be_passive_and_records_nothing_and_every_write_is_refused() {
    let app = App::new();
    app.project().await;
    for op in served_here() {
        let caller = format!("mac:p-{}", op.id);
        let req = request(&concrete(op), op.method)
            .agent(&caller)
            .header("muster-agent-passive", "true");
        let reply = app.send(req).await;
        let refused = reply
            .problem_detail()
            .is_some_and(|detail| detail.contains("Muster-Agent-Passive"));
        assert_eq!(refused, op.writes(), "{} {}", op.id, op.path);
        if op.writes() {
            reply.expect_problem(muster_core::ExitCode::BadInput);
        }
        assert_eq!(
            app.store.agent(&super::agent(&caller)),
            None,
            "{} {} recorded its passive caller",
            op.id,
            op.path
        );
    }
}

#[tokio::test]
async fn a_passive_read_is_authenticated_as_any_other() {
    let app = App::new();
    let passive = |agent: &str| {
        Req::get("/push")
            .agent(agent)
            .header("muster-agent-passive", "true")
    };
    let mut req = passive("mac:human");
    req.token = None;
    app.send(req)
        .await
        .expect_problem(muster_core::ExitCode::Unauthorized);
    let mut req = passive("mac:human");
    req.token = Some("not-a-token");
    app.send(req)
        .await
        .expect_problem(muster_core::ExitCode::Unauthorized);
    let mut req = passive("mac:human");
    req.agent = None;
    app.send(req)
        .await
        .expect_problem(muster_core::ExitCode::BadInput);
    // The Mac's token can't read as the PC's human, passive or not.
    app.send(passive("debian:human"))
        .await
        .expect_problem(muster_core::ExitCode::Unauthorized);
    app.send(passive("mac:human")).await.expect(StatusCode::OK);
}
