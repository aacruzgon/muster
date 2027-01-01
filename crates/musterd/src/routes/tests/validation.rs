//! Input is checked as it is read, through the core types, and refused with the right
//! problem before the store sees it.

use axum::http::StatusCode;
use muster_api::Method;
use muster_core::ExitCode;
use serde_json::{Value, json};

use super::{App, Req};

fn bad(reply: &super::Reply) -> String {
    assert_eq!(
        reply.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        reply.text()
    );
    reply.problem().detail().to_owned()
}

#[tokio::test]
async fn a_lease_must_be_a_duration_from_one_second_to_a_day() {
    let app = App::new();
    app.project().await;
    let task = app.task("Work").await;
    let token = app.claim("mac:w1", &task).await;
    for lease in ["0s", "999ms", "24h 1s", "25h", "-5m", "soon", "", "15"] {
        let claim = app
            .post(&format!("/tasks/{task}/claim"), &json!({"lease": lease}))
            .await;
        bad(&claim);
        let renew = app
            .post(
                &format!("/tasks/{task}/renew"),
                &json!({"token": token, "lease": lease}),
            )
            .await;
        bad(&renew);
        let next = app.post("/claims", &json!({"lease": lease})).await;
        bad(&next);
    }
    // The bounds themselves, and a lease that isn't text.
    for lease in ["1s", "24h", "90m", "1h 30m"] {
        app.post(
            &format!("/tasks/{task}/renew"),
            &json!({"token": token, "lease": lease}),
        )
        .await
        .expect(StatusCode::OK);
    }
    bad(&app
        .post(&format!("/tasks/{task}/claim"), &json!({"lease": 900}))
        .await);
}

#[tokio::test]
async fn a_project_key_and_name_must_be_valid() {
    let app = App::new();
    for (key, name) in [
        ("UWB", "ok"),
        ("1uwb", "ok"),
        ("", "ok"),
        ("a-very-long-project-key", "ok"),
        ("uwb", ""),
        ("uwb", "   "),
        ("uwb", "line\nbreak"),
        ("uwb", "tab\there"),
    ] {
        let reply = app
            .post("/projects", &json!({"key": key, "name": name}))
            .await;
        bad(&reply);
    }
    let too_long = "x".repeat(101);
    bad(&app
        .post("/projects", &json!({"key": "uwb", "name": too_long}))
        .await);
    app.post("/projects", &json!({"key": "uwb", "name": "x".repeat(100)}))
        .await
        .expect(StatusCode::CREATED);
    // Nothing invalid was stored.
    assert_eq!(
        app.get("/projects").await.json()["projects"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn a_remote_that_is_not_a_remote_url_is_refused_and_not_mapped() {
    let app = App::new();
    app.project().await;
    for url in [
        "",
        "u",
        "two words",
        "/srv/git/uwb.git",
        "file:///srv/git/uwb.git",
        "https://github.com",
        "https://github.com/",
        "git@github.com:",
        "https://github.com/org/my repo",
    ] {
        let reply = app
            .post(
                "/projects/uwb/repos",
                &json!({"repo": {"by": "remote", "url": url}}),
            )
            .await;
        bad(&reply);
        reply.expect_problem(ExitCode::BadInput);
    }
    // A remote with no `url`, or one that isn't text, is no better.
    for repo in [json!({"by": "remote"}), json!({"by": "remote", "url": 3})] {
        bad(&app
            .post("/projects/uwb/repos", &json!({ "repo": repo }))
            .await);
    }
    // Nothing was mapped, and a real remote still is, in every spelling of the forms.
    assert_eq!(
        app.get("/projects").await.json()["projects"][0]["repos"],
        json!([])
    );
    for url in [
        "https://github.com/org/uwb/.git",
        "git@github.com:org/uwb.git",
        "github.com/org/uwb",
    ] {
        app.post(
            "/projects/uwb/repos",
            &json!({"repo": {"by": "remote", "url": url}}),
        )
        .await
        .expect(StatusCode::OK);
    }
    // All three are one remote.
    assert_eq!(
        app.get("/projects").await.json()["projects"][0]["repos"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn a_note_kind_is_one_of_the_set_and_the_rest_are_refused() {
    let app = App::new();
    app.project().await;
    let task = app.task("Work").await;
    for kind in ["", "Progress", "status", "reports", "PROGRESS"] {
        let reply = app
            .post(
                &format!("/tasks/{task}/notes"),
                &json!({"kind": kind, "body": "x"}),
            )
            .await;
        bad(&reply);
    }
    for kind in ["progress", "finding", "question", "report", "comment"] {
        app.post(
            &format!("/tasks/{task}/notes"),
            &json!({"kind": kind, "body": "x"}),
        )
        .await
        .expect(StatusCode::CREATED);
    }
    // A release's note kind, likewise.
    let token = app.claim("mac:w1", &task).await;
    bad(&app
        .post(
            &format!("/tasks/{task}/release"),
            &json!({"token": token, "note": "x", "note_kind": "essay"}),
        )
        .await);
    bad(&app
        .post(&format!("/tasks/{task}/notes"), &json!({"body": "no kind"}))
        .await);
}

#[tokio::test]
async fn other_bodies_are_checked_too() {
    let app = App::new();
    app.project().await;
    let task = app.task("Work").await;
    let cases: Vec<(&str, Value)> = vec![
        ("/tasks", json!({"project": "uwb"})),
        ("/tasks", json!({"project": "uwb", "title": ""})),
        (
            "/tasks",
            json!({"project": "uwb", "title": "x".repeat(201)}),
        ),
        (
            "/tasks",
            json!({"project": "uwb", "title": "x", "priority": 5}),
        ),
        (
            "/tasks",
            json!({"project": "uwb", "title": "x", "kind": "story"}),
        ),
        (
            "/tasks",
            json!({"project": "uwb", "title": "x", "blocks": ["nope"]}),
        ),
        (
            "/tasks",
            json!({"project": "uwb", "title": "x", "surprise": true}),
        ),
        ("/projects", json!({"key": "uwb"})),
        ("/subscriptions", json!({"project": "UWB"})),
        ("/subscriptions", json!({"notices": ["gossip"]})),
        ("/subscriptions", json!({"notices": ["taken_back"]})),
        ("/subscriptions", json!({"address": "mac:x"})),
        (
            "/subscriptions",
            json!({"add": true, "notices": ["note_added"]}),
        ),
        (
            "/subscriptions",
            json!({"add": true, "expires_at": "2027-01-01T00:00:00Z"}),
        ),
        ("/inbox/read", json!({"through": -1})),
        ("/inbox/read", json!({})),
        ("/push", json!({"target": "slack"})),
        ("/push", json!({"target": "webhook:a b"})),
        ("/claims", json!({"project": "UWB"})),
        ("/tasks/uwb-1/close", json!({"outcome": "finished"})),
        ("/tasks/uwb-1/close", json!({})),
        (
            "/tasks/uwb-1/block",
            json!({"on": "weather", "reason": "x"}),
        ),
        ("/tasks/uwb-1/block", json!({"on": "person"})),
        ("/tasks/uwb-1/defer", json!({"until": "tomorrow"})),
        (
            "/tasks/uwb-1/links",
            json!({"kind": "loves", "to": "uwb-2"}),
        ),
        ("/tasks/uwb-1/links", json!({"kind": "blocks", "to": "uwb"})),
        ("/tasks/uwb-1/renew", json!({"token": "not hex"})),
        ("/tasks/uwb-1/renew", json!({})),
        ("/tasks/uwb-1/reopen", json!({})),
    ];
    for (path, body) in cases {
        let reply = app.post(path, &body).await;
        assert_eq!(
            reply.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{path} {body}: {}",
            reply.text()
        );
        reply.expect_problem(ExitCode::BadInput);
    }
    let _ = task;
}

#[tokio::test]
async fn a_body_that_is_not_json_and_a_path_that_is_not_an_id_are_bad_input() {
    let app = App::new();
    app.project().await;
    for raw in [
        "{",
        "[1,2]",
        "\"text\"",
        "{\"project\": \"uwb\", \"title\": }",
        "\u{0}",
    ] {
        let reply = app
            .send(
                Req::new(Method::Post, "/tasks")
                    .raw(raw)
                    .key(&app.fresh_key()),
            )
            .await;
        bad(&reply);
    }
    for path in [
        "/tasks/UWB-1/claim",
        "/tasks/uwb/claim",
        "/tasks/uwb-0/claim",
        "/tasks/uwb-x/claim",
    ] {
        bad(&app.post(path, &json!({})).await);
    }
    // An empty body is `{}`: a claim asks for the default lease, a create is missing fields.
    let task = app.task("Work").await;
    let claim = app
        .send(Req::new(Method::Post, &format!("/tasks/{task}/claim")).key(&app.fresh_key()))
        .await;
    claim.expect(StatusCode::OK);
    assert_eq!(
        claim.json()["lease_until"],
        (app.clock.now() + jiff::SignedDuration::from_mins(15)).to_string(),
        "the configured default"
    );
    assert_eq!(claim.json()["lease"], "15m", "the configured default, said");
    bad(&app
        .send(Req::new(Method::Post, "/tasks").key(&app.fresh_key()))
        .await);
}

#[tokio::test]
async fn query_parameters_are_checked_and_unknown_ones_refused() {
    let app = App::new();
    app.project().await;
    for path in [
        "/ready?limit=abc",
        "/ready?limit=0",
        "/ready?limit=-1",
        "/ready?limit=1&limit=2",
        "/ready?project=UWB",
        "/ready?color=red",
        "/tasks?status=sleeping",
        "/tasks?claimed_by=nobody",
        "/tasks/uwb-1?events=yes",
    ] {
        let reply = app.get(path).await;
        assert_eq!(
            reply.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{path}: {}",
            reply.text()
        );
        reply.expect_problem(ExitCode::BadInput);
    }
}

#[tokio::test]
async fn undeclared_query_parameters_are_refused_before_a_write() {
    let app = App::new();
    app.project().await;
    app.get("/tasks?project=uwb").await.expect(StatusCode::OK);

    let body = json!({"project": "uwb", "title": "Work"});
    let key = app.fresh_key();
    let agent = "mac:rejected-query";
    let refused = app
        .send(
            Req::write(Method::Post, "/tasks?pr%6Fject=uwb", &body)
                .key(&key)
                .agent(agent),
        )
        .await;
    assert_eq!(bad(&refused), "unknown query parameter project");
    assert!(app.store.agent(&agent.parse().unwrap()).is_some());
    assert_eq!(app.store.request_count(), 1, "only the project was written");
    app.send(
        Req::write(Method::Post, "/tasks", &body)
            .key(&key)
            .agent(agent),
    )
    .await
    .expect(StatusCode::CREATED);

    let refused = app.get("/projects?bogus=1").await;
    assert_eq!(bad(&refused), "unknown query parameter bogus");
}

#[tokio::test]
async fn a_write_that_takes_no_body_refuses_one_with_fields() {
    // `unblock`, `unlink`, `unsubscribe` and `clearPush` have no body in `OPERATIONS`: a field sent to one
    // is a mistake, such as a `force` the caller thinks counts, and is refused, not ignored.
    let app = App::new();
    app.project().await;
    let a = app.task("a").await;
    let b = app.task("b").await;
    app.post(
        &format!("/tasks/{a}/links"),
        &json!({"kind": "blocks", "to": b.to_string()}),
    )
    .await
    .expect(StatusCode::CREATED);
    app.post(
        &format!("/tasks/{a}/block"),
        &json!({"on": "person", "reason": "waiting"}),
    )
    .await
    .expect(StatusCode::OK);
    let with_field = json!({"force": true});
    for (method, path) in [
        (Method::Post, format!("/tasks/{a}/unblock")),
        (Method::Delete, format!("/tasks/{a}/links/blocks/{b}")),
        (Method::Delete, "/subscriptions".to_owned()),
        (Method::Delete, "/push".to_owned()),
    ] {
        let reply = app
            .send(Req::write(method, &path, &with_field).key(&app.fresh_key()))
            .await;
        assert!(bad(&reply).contains("force"), "{path}: {}", reply.text());
        for body in ["[1]", "\"x\"", "3"] {
            let reply = app
                .send(Req::new(method, &path).raw(body).key(&app.fresh_key()))
                .await;
            bad(&reply);
        }
    }
    // Nothing happened; an empty body, or `{}`, is what they take.
    let task = app.get(&format!("/tasks/{a}")).await.json();
    assert_eq!(task["task"]["status"], "blocked", "{task}");
    assert_eq!(task["links"].as_array().unwrap().len(), 1, "{task}");
    app.send(Req::new(Method::Post, &format!("/tasks/{a}/unblock")).key(&app.fresh_key()))
        .await
        .expect(StatusCode::OK);
    app.send(
        Req::write(
            Method::Delete,
            &format!("/tasks/{a}/links/blocks/{b}"),
            &json!({}),
        )
        .key(&app.fresh_key()),
    )
    .await
    .expect(StatusCode::NO_CONTENT);
}
