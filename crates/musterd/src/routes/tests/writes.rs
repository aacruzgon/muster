//! Each write's success path: what the store is asked, what the answer shows, and who the
//! event names.

use axum::http::StatusCode;
use jiff::SignedDuration;
use muster_api::Method;
use muster_core::{ExitCode, TaskId};
use serde_json::{Value, json};

use muster_store::Store as _;

use super::{App, Req, id, t0};

fn status_of(task: &Value) -> &str {
    task["status"].as_str().unwrap()
}

#[tokio::test]
async fn a_project_is_added_listed_and_mapped_to_a_repository() {
    let app = App::new();
    let added = app
        .post(
            "/projects",
            &json!({"key": "uwb", "name": "UWB positioning"}),
        )
        .await;
    added.expect(StatusCode::CREATED);
    assert_eq!(
        added.json(),
        json!({
            "key": "uwb", "name": "UWB positioning", "repos": [],
            "next_number": 1, "created_at": (t0() + jiff::SignedDuration::from_millis(10)).to_string()
        })
    );
    let mapped = app
        .post(
            "/projects/uwb/repos",
            &json!({"repo": {"by": "remote", "url": "git@github.com:aacruzgon/uwb.git"}}),
        )
        .await;
    mapped.expect(StatusCode::OK);
    let mapped_path = app
        .post(
            "/projects/uwb/repos",
            &json!({"repo": {"by": "path", "machine": "mac", "path": "/Users/a/uwb"}}),
        )
        .await;
    mapped_path.expect(StatusCode::OK);
    assert_eq!(mapped_path.json()["repos"].as_array().unwrap().len(), 2);
    let listed = app.get("/projects").await;
    listed.expect(StatusCode::OK);
    assert_eq!(listed.json()["projects"][0]["key"], "uwb");
    assert_eq!(listed.json()["projects"][0]["repos"][1]["machine"], "mac");
}

#[tokio::test]
async fn a_task_is_created_with_every_field_and_its_edges() {
    let app = App::new();
    app.project().await;
    let epic = app
        .post(
            "/tasks",
            &json!({"project": "uwb", "title": "Epic", "kind": "epic"}),
        )
        .await;
    epic.expect(StatusCode::CREATED);
    let blocked = app.task("Blocked by the new one").await;
    let created = app
        .post(
            "/tasks",
            &json!({
                "project": "uwb", "title": "Ranging", "body": "Do the ranging.",
                "kind": "bug", "priority": 1, "labels": ["rf", "mac"],
                "acceptance": ["it ranges"], "files": ["src/range.rs"],
                "blocks": [blocked.to_string()], "parent": "uwb-1"
            }),
        )
        .await;
    created.expect(StatusCode::CREATED);
    let task = created.json();
    assert_eq!(task["schema"], "muster.task/1");
    assert_eq!(task["id"], "uwb-3");
    assert_eq!(task["kind"], "bug");
    assert_eq!(task["priority"], 1);
    assert_eq!(task["labels"], json!(["mac", "rf"]));
    assert_eq!(status_of(&task), "open");
    assert!(task.get("claim").is_none());
    let shown = app.get("/tasks/uwb-3").await;
    assert_eq!(shown.json()["task"], task);
    let links = shown.json()["links"].clone();
    assert_eq!(links.as_array().unwrap().len(), 2, "{links}");
}

#[tokio::test]
async fn a_task_says_which_agent_created_it_and_a_body_cant() {
    let app = App::new();
    app.project().await;
    let create = |body: Value| Req::write(Method::Post, "/tasks", &body).agent("mac:opener");
    let body = json!({"project": "uwb", "title": "Ranging"});
    let created = app.send(create(body.clone()).key("\"c1\"")).await;
    created.expect(StatusCode::CREATED);
    assert_eq!(created.json()["created_by"], "mac:opener");
    // Another agent's claim doesn't change it, and every view carries it.
    app.claim("mac:worker", &"uwb-1".parse().unwrap()).await;
    let shown = app.get("/tasks/uwb-1").await.json();
    assert_eq!(shown["task"]["created_by"], "mac:opener");
    assert_eq!(shown["task"]["claim"]["agent"], "mac:worker");
    let listed = app.get("/tasks?project=uwb").await.json();
    assert_eq!(listed["tasks"][0]["created_by"], "mac:opener");
    // It is the caller's identity, never a field of the request.
    let mut forged = body;
    forged["created_by"] = json!("mac:somebody");
    let refused = app.send(create(forged).key("\"c2\"")).await;
    refused.expect_problem(ExitCode::BadInput);
}

#[tokio::test]
async fn a_task_is_edited_and_a_holder_refuses_another_agents_edit() {
    let app = App::new();
    app.project().await;
    let task = app.task("Old title").await;
    let edited = app
        .patch(
            &format!("/tasks/{task}"),
            &json!({"title": "New title", "priority": 0, "add_labels": ["a"], "acceptance": ["x"]}),
        )
        .await;
    edited.expect(StatusCode::OK);
    assert_eq!(edited.json()["title"], "New title");
    assert_eq!(edited.json()["labels"], json!(["a"]));

    app.claim("mac:holder", &task).await;
    let refused = app
        .send(
            Req::write(
                Method::Patch,
                &format!("/tasks/{task}"),
                &json!({"title": "Hijack"}),
            )
            .agent("mac:other")
            .key("\"e1\""),
        )
        .await;
    let problem = refused.expect_problem(ExitCode::AlreadyClaimed);
    assert!(
        problem.detail().contains("mac:holder"),
        "{}",
        problem.detail()
    );
    let forced = app
        .send(
            Req::write(
                Method::Patch,
                &format!("/tasks/{task}"),
                &json!({"title": "Forced", "force": true}),
            )
            .agent("mac:other")
            .key("\"e2\""),
        )
        .await;
    forced.expect(StatusCode::OK);
    assert_eq!(forced.json()["title"], "Forced");
}

#[tokio::test]
async fn an_edge_is_added_and_removed() {
    let app = App::new();
    app.project().await;
    let (a, b) = (app.task("a").await, app.task("b").await);
    let linked = app
        .post(
            &format!("/tasks/{a}/links"),
            &json!({"kind": "blocks", "to": b.to_string()}),
        )
        .await;
    linked.expect(StatusCode::CREATED);
    assert_eq!(
        linked.json(),
        json!({"kind": "blocks", "from": a.to_string(), "to": b.to_string()})
    );
    let unlinked = app.delete(&format!("/tasks/{a}/links/blocks/{b}")).await;
    unlinked.expect(StatusCode::NO_CONTENT);
    assert_eq!(unlinked.text(), "");
    assert_eq!(
        app.get(&format!("/tasks/{a}")).await.json()["links"],
        json!([])
    );
}

#[tokio::test]
async fn claim_renew_release_close_and_the_token_in_between() {
    let app = App::new();
    app.project().await;
    let task = app.task("Work").await;
    let claimed = app
        .post(&format!("/tasks/{task}/claim"), &json!({"lease": "10m"}))
        .await;
    claimed.expect(StatusCode::OK);
    let claim = claimed.json();
    let token = claim["token"].as_str().unwrap().to_owned();
    assert_eq!(claim["task"], task.to_string());
    assert_eq!(claim["mode"], "fresh");
    assert_eq!(claim["repeat"], "new");
    assert_eq!(claim["epoch"], 1);
    assert_eq!(
        claim["lease_until"],
        (app.clock.now() + jiff::SignedDuration::from_mins(10)).to_string()
    );
    assert_eq!(claim["lease"], "10m");

    // No other answer carries the token.
    let shown = app
        .get(&format!("/tasks/{task}?events=true&notes=true"))
        .await;
    assert!(!shown.text().contains(&token), "{}", shown.text());
    let listed = app.get("/tasks").await;
    assert!(!listed.text().contains(&token));
    assert_eq!(shown.json()["task"]["claim"]["agent"], "mac:w1");
    // Every view of the claim says how long its lease is, the list and the ready list too.
    assert_eq!(shown.json()["task"]["claim"]["lease"], "10m");
    let listed = listed.json();
    let held = listed["tasks"]
        .as_array()
        .and_then(|tasks| tasks.iter().find(|t| t["id"] == task.to_string()))
        .unwrap_or_else(|| panic!("{listed}"));
    assert_eq!(held["claim"]["lease"], "10m");

    let renewed = app
        .post(
            &format!("/tasks/{task}/renew"),
            &json!({"token": token, "lease": "20m"}),
        )
        .await;
    renewed.expect(StatusCode::OK);
    assert_eq!(renewed.json()["mode"], "extended");
    assert_eq!(
        renewed.json()["lease_until"],
        (app.clock.now() + jiff::SignedDuration::from_mins(20)).to_string()
    );
    assert_eq!(renewed.json()["lease"], "20m");
    let shown = app.get(&format!("/tasks/{task}")).await.json();
    assert_eq!(
        shown["task"]["claim"]["lease"], "20m",
        "the renewal's length"
    );
    // A renewal that asks for no length gets the server's default, 15 minutes, which doesn't
    // shorten the 20 minutes that run, so the 20 stand.
    let renewed = app
        .post(&format!("/tasks/{task}/renew"), &json!({"token": token}))
        .await;
    renewed.expect(StatusCode::OK);
    assert_eq!(renewed.json()["lease"], "20m");

    let released = app
        .post(
            &format!("/tasks/{task}/release"),
            &json!({"token": token, "note": "back to you", "note_kind": "report"}),
        )
        .await;
    released.expect(StatusCode::OK);
    assert_eq!(status_of(&released.json()), "open");
    let notes = app.get(&format!("/tasks/{task}?notes=true")).await.json();
    assert_eq!(notes["notes"][0]["kind"], "report");
    assert_eq!(notes["notes"][0]["body"], "back to you");
    assert_eq!(notes["notes"][0]["author"], "mac:w1");

    let token = app.claim("mac:w1", &task).await;
    let closed = app
        .post(
            &format!("/tasks/{task}/close"),
            &json!({"token": token, "outcome": "done", "report": "all done"}),
        )
        .await;
    closed.expect(StatusCode::OK);
    let closed = closed.json();
    assert_eq!(status_of(&closed), "closed");
    assert_eq!(closed["outcome"], "done");
    assert_eq!(closed["report"], "all done");
}

#[tokio::test]
async fn claim_with_no_id_takes_the_top_ready_task_and_never_an_epic() {
    let app = App::new();
    app.project().await;
    app.post(
        "/tasks",
        &json!({"project": "uwb", "title": "Epic", "kind": "epic", "priority": 0}),
    )
    .await
    .expect(StatusCode::CREATED);
    let task = app.task("Ordinary").await;
    let claimed = app
        .post("/claims", &json!({"project": "uwb", "lease": "5m"}))
        .await;
    claimed.expect(StatusCode::OK);
    assert_eq!(claimed.json()["task"], task.to_string());
    // Nothing else is ready: the epic is never handed out.
    let nothing = app.post("/claims", &json!({})).await;
    nothing.expect_problem(ExitCode::NotFound);
    assert_eq!(nothing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_task_is_blocked_unblocked_deferred_closed_and_reopened() {
    let app = App::new();
    app.project().await;
    let task = app.task("Work").await;
    let blocked = app
        .post(
            &format!("/tasks/{task}/block"),
            &json!({"on": "person", "reason": "waiting for an answer"}),
        )
        .await;
    blocked.expect(StatusCode::OK);
    assert_eq!(status_of(&blocked.json()), "blocked");
    assert_eq!(blocked.json()["blocked"]["on"], "person");
    let unblocked = app
        .post(&format!("/tasks/{task}/unblock"), &json!({}))
        .await;
    unblocked.expect(StatusCode::OK);
    assert_eq!(status_of(&unblocked.json()), "open");

    let deferred = app
        .post(
            &format!("/tasks/{task}/defer"),
            &json!({"until": "2027-01-01T00:00:00Z"}),
        )
        .await;
    deferred.expect(StatusCode::OK);
    assert_eq!(deferred.json()["defer_until"], "2027-01-01T00:00:00Z");
    let ready = app.get("/ready").await.json();
    assert!(ready["tasks"].as_array().unwrap().is_empty(), "{ready}");
    let cleared = app
        .post(&format!("/tasks/{task}/defer"), &json!({"until": null}))
        .await;
    cleared.expect(StatusCode::OK);
    assert!(cleared.json().get("defer_until").is_none());

    let closed = app
        .post(
            &format!("/tasks/{task}/close"),
            &json!({"outcome": "wontfix", "report": "no"}),
        )
        .await;
    closed.expect(StatusCode::OK);
    let reopened = app
        .post(
            &format!("/tasks/{task}/reopen"),
            &json!({"why": "it matters after all"}),
        )
        .await;
    reopened.expect(StatusCode::OK);
    assert_eq!(status_of(&reopened.json()), "open");
    let notes = app.get(&format!("/tasks/{task}?notes=true")).await.json();
    let bodies: Vec<_> = notes["notes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["body"].as_str().unwrap())
        .collect();
    assert!(bodies.contains(&"it matters after all"), "{bodies:?}");
}

#[tokio::test]
async fn a_note_is_added_by_the_caller() {
    let app = App::new();
    app.project().await;
    let task = app.task("Work").await;
    let note = app
        .send(
            Req::write(
                Method::Post,
                &format!("/tasks/{task}/notes"),
                &json!({"kind": "finding", "body": "the sky is blue"}),
            )
            .agent("mac:noter")
            .key("\"n1\""),
        )
        .await;
    note.expect(StatusCode::CREATED);
    assert_eq!(
        note.json(),
        json!({
            "task": task.to_string(), "author": "mac:noter", "kind": "finding",
            "body": "the sky is blue", "created_at": note.json()["created_at"]
        })
    );
}

/// A second note of one source, under another key and by anybody, writes nothing and is
/// answered with the first.
#[tokio::test]
async fn a_note_of_a_source_the_task_has_is_answered_with_the_first() {
    let app = App::new();
    app.project().await;
    let task = app.task("Work").await;
    let path = format!("/tasks/{task}/notes");
    let source = "https://example.com/pull/1#issuecomment-2 2026-12-29T22:10:00Z";
    let first = app
        .post(
            &path,
            &json!({"kind": "comment", "body": "keep it", "source": source}),
        )
        .await;
    first.expect(StatusCode::CREATED);
    assert_eq!(first.json()["source"], source);
    assert_eq!(first.json()["kind"], "comment");
    let before = app.get(&format!("/tasks/{task}?notes=true")).await.json();
    let again = app
        .send(
            Req::write(
                Method::Post,
                &path,
                &json!({"kind": "finding", "body": "another", "source": source}),
            )
            .agent("mac:other")
            .key("\"again\""),
        )
        .await;
    again.expect(StatusCode::CREATED);
    assert_eq!(again.json(), first.json());
    let after = app.get(&format!("/tasks/{task}?notes=true")).await.json();
    assert_eq!(after, before);
    assert_eq!(after["notes"], json!([first.json()]));
    app.post(
        &path,
        &json!({"kind": "comment", "body": "x", "source": "two\nlines"}),
    )
    .await
    .expect_problem(ExitCode::BadInput);
}

#[tokio::test]
async fn the_subscriptions_read_are_the_callers_own_and_live() {
    let app = &App::new();
    app.project().await;
    let subscribe = |agent: &'static str, body: Value| {
        let key = app.fresh_key();
        async move {
            app.send(
                Req::write(Method::Post, "/subscriptions", &body)
                    .agent(agent)
                    .key(&key),
            )
            .await
            .expect(StatusCode::OK);
        }
    };
    let read = |agent: &'static str| async move {
        let reply = app.send(Req::get("/subscriptions").agent(agent)).await;
        reply.expect(StatusCode::OK);
        reply.json()
    };
    // None yet: an empty list.
    assert_eq!(read("mac:orch").await, json!({"subscriptions": []}));
    subscribe("mac:orch", json!({"project": "uwb"})).await;
    subscribe(
        "mac:orch",
        json!({"notices": ["health"], "expires_at": "2027-01-01T00:00:00Z"}),
    )
    .await;
    subscribe(
        "mac:other",
        json!({"project": "uwb", "notices": ["claimed"]}),
    )
    .await;
    // A subscription that lapses tomorrow is gone once it has.
    subscribe(
        "mac:other",
        json!({"notices": ["ready"], "expires_at": "2026-11-25T00:00:00Z"}),
    )
    .await;
    // Every project's first, then by project; another agent's never.
    assert_eq!(
        read("mac:orch").await,
        json!({"subscriptions": [
            {"agent": "mac:orch", "notices": ["health"], "expires_at": "2027-01-01T00:00:00Z"},
            {"agent": "mac:orch", "project": "uwb",
             "notices": ["ready", "blocked", "closed", "expired"]},
        ]})
    );
    assert_eq!(
        read("mac:other").await["subscriptions"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    app.advance(SignedDuration::from_hours(25));
    assert_eq!(
        read("mac:other").await,
        json!({"subscriptions": [
            {"agent": "mac:other", "project": "uwb", "notices": ["claimed"]},
        ]})
    );
    // An agent with none reads none, whoever else has some.
    assert_eq!(read("mac:nobody").await, json!({"subscriptions": []}));
    // The read takes no query: a project is chosen by the reader, not the server.
    app.send(Req::get("/subscriptions?project=uwb").agent("mac:orch"))
        .await
        .expect_problem(ExitCode::BadInput);
}

#[tokio::test]
async fn a_push_target_set_if_unset_never_replaces_one_and_answers_the_one_in_force() {
    let app = &App::new();
    let push = |agent: &'static str, body: Value, key: String| async move {
        app.send(
            Req::write(Method::Post, "/push", &body)
                .agent(agent)
                .key(&key),
        )
        .await
    };
    let rex_if_unset = json!({"target": "rex", "if_unset": true});
    // None set: it sets it.
    let set = push("mac:w1", rex_if_unset.clone(), app.fresh_key()).await;
    set.expect(StatusCode::OK);
    assert_eq!(set.json(), json!({"target": "rex"}));
    // A webhook chosen before stays chosen, and is the answer.
    push(
        "mac:orch",
        json!({"target": "webhook:ops"}),
        app.fresh_key(),
    )
    .await
    .expect(StatusCode::OK);
    let key = app.fresh_key();
    let kept = push("mac:orch", rex_if_unset.clone(), key.clone()).await;
    kept.expect(StatusCode::OK);
    assert_eq!(kept.json(), json!({"target": "webhook:ops"}));
    let shown = app.send(Req::get("/push").agent("mac:orch")).await;
    assert_eq!(shown.json(), json!({"target": "webhook:ops"}));
    // A replay answers what the first answered, though the target has changed since.
    app.send(Req::delete("/push").agent("mac:orch").key(&app.fresh_key()))
        .await
        .expect(StatusCode::NO_CONTENT);
    let replayed = push("mac:orch", rex_if_unset.clone(), key).await;
    assert_eq!(replayed.json(), json!({"target": "webhook:ops"}));
    assert_eq!(
        app.send(Req::get("/push").agent("mac:orch")).await.json(),
        json!({})
    );
    // `if_unset: false` is a plain set, which replaces.
    push(
        "mac:w1",
        json!({"target": "webhook:ops", "if_unset": false}),
        app.fresh_key(),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(
        app.send(Req::get("/push").agent("mac:w1")).await.json(),
        json!({"target": "webhook:ops"})
    );
    // A webhook musterd doesn't define is refused before the store is asked.
    push(
        "mac:w2",
        json!({"target": "webhook:nowhere", "if_unset": true}),
        app.fresh_key(),
    )
    .await
    .expect_problem(ExitCode::BadInput);
    assert_eq!(
        app.send(Req::get("/push").agent("mac:w2")).await.json(),
        json!({})
    );
}

#[tokio::test]
async fn a_subscription_with_add_keeps_what_it_had_and_answers_the_whole() {
    let app = &App::new();
    app.project().await;
    let subscribe = |body: Value, key: String| async move {
        app.send(
            Req::write(Method::Post, "/subscriptions", &body)
                .agent("mac:orch")
                .key(&key),
        )
        .await
    };
    let read = || async {
        app.send(Req::get("/subscriptions").agent("mac:orch"))
            .await
            .json()["subscriptions"]
            .clone()
    };
    let end = "2026-11-25T00:00:00Z";
    subscribe(
        json!({"project": "uwb", "notices": ["health"], "expires_at": end}),
        app.fresh_key(),
    )
    .await
    .expect(StatusCode::OK);
    let add = json!({"project": "uwb", "notices": ["ready", "step"], "add": true});
    let key = app.fresh_key();
    let added = subscribe(add.clone(), key.clone()).await;
    added.expect(StatusCode::OK);
    let whole = json!({"agent": "mac:orch", "project": "uwb",
                       "notices": ["ready", "health", "step"], "expires_at": end});
    assert_eq!(added.json(), whole);
    assert_eq!(read().await, json!([whole]));
    // Another project's, here every project's, is a subscription of its own, made with the
    // default kinds when none are named.
    let every = subscribe(json!({"add": true}), app.fresh_key()).await;
    every.expect(StatusCode::OK);
    let every = every.json();
    assert_eq!(
        every,
        json!({"agent": "mac:orch", "notices": ["ready", "blocked", "closed", "expired"]})
    );
    // `add: false` is a plain subscription, which replaces.
    let plain = json!({"project": "uwb", "notices": ["closed"], "add": false});
    let replaced = subscribe(plain, app.fresh_key()).await;
    replaced.expect(StatusCode::OK);
    assert_eq!(replaced.json()["notices"], json!(["closed"]));
    // A replay answers what the first answered, and adds nothing again.
    assert_eq!(subscribe(add, key).await.json(), whole);
    assert_eq!(read().await, json!([every, replaced.json()]));
    // One that has lapsed is none: neither its kinds nor its end come back.
    let short = json!({"project": "uwb", "notices": ["health"], "expires_at": end});
    subscribe(short, app.fresh_key())
        .await
        .expect(StatusCode::OK);
    app.advance(SignedDuration::from_hours(25));
    let afresh = json!({"project": "uwb", "notices": ["ready"], "add": true});
    let afresh = subscribe(afresh, app.fresh_key()).await;
    afresh.expect(StatusCode::OK);
    assert_eq!(
        afresh.json(),
        json!({"agent": "mac:orch", "project": "uwb", "notices": ["ready"]})
    );
    // A project that doesn't exist, and an end, which adding would leave unused.
    subscribe(json!({"project": "nope", "add": true}), app.fresh_key())
        .await
        .expect_problem(ExitCode::NotFound);
    let ended = subscribe(json!({"add": true, "expires_at": end}), app.fresh_key()).await;
    ended.expect_problem(ExitCode::BadInput);
    assert!(
        ended
            .problem_detail()
            .is_some_and(|d| d.contains("expires_at")),
        "{}",
        ended.text()
    );
}

#[tokio::test]
async fn a_subscription_is_the_callers_added_replaced_and_removed() {
    let app = App::new();
    app.project().await;
    let subscribed = app
        .send(
            Req::write(Method::Post, "/subscriptions", &json!({"project": "uwb"}))
                .agent("mac:orch-ad")
                .key(&app.fresh_key()),
        )
        .await;
    subscribed.expect(StatusCode::OK);
    // The subscription is the caller's; no notices asked for means the default four.
    assert_eq!(subscribed.json()["agent"], "mac:orch-ad");
    assert_eq!(
        subscribed.json()["notices"],
        json!(["ready", "blocked", "closed", "expired"])
    );
    let replaced = app
        .send(
            Req::write(
                Method::Post,
                "/subscriptions",
                &json!({"project": "uwb", "notices": ["closed", "claimed", "health"],
                        "expires_at": "2027-01-01T00:00:00Z"}),
            )
            .agent("mac:orch-ad")
            .key(&app.fresh_key()),
        )
        .await;
    replaced.expect(StatusCode::OK);
    assert_eq!(
        replaced.json()["notices"],
        json!(["closed", "claimed", "health"])
    );
    let live = app.store.subscriptions(t0()).await.unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].agent, "mac:orch-ad".parse().unwrap());
    // A holder's kind follows the claim and can't be subscribed to; a body can't name
    // another agent.
    let holder = app
        .post("/subscriptions", &json!({"notices": ["note_added"]}))
        .await;
    holder.expect_problem(ExitCode::BadInput);
    assert!(
        holder
            .problem_detail()
            .is_some_and(|d| d.contains("note_added")),
        "{}",
        holder.text()
    );
    let other = app
        .post("/subscriptions", &json!({"address": "mac:other"}))
        .await;
    other.expect_problem(ExitCode::BadInput);
    // `rex-agent` tells by this text that a server is older than a field, such as `add`.
    assert!(
        other
            .problem_detail()
            .is_some_and(|d| d.contains("unknown field `address`")),
        "{}",
        other.text()
    );
    // Another agent's removal removes its own subscription, not this one.
    app.send(
        Req::delete("/subscriptions?project=uwb")
            .agent("mac:other")
            .key(&app.fresh_key()),
    )
    .await
    .expect(StatusCode::NO_CONTENT);
    assert_eq!(app.store.subscriptions(t0()).await.unwrap().len(), 1);
    let removed = app
        .send(
            Req::delete("/subscriptions?project=uwb")
                .agent("mac:orch-ad")
                .key(&app.fresh_key()),
        )
        .await;
    removed.expect(StatusCode::NO_CONTENT);
    assert_eq!(
        app.store.subscriptions(t0()).await.unwrap(),
        Vec::<muster_core::Subscription>::new()
    );
    let again = app
        .send(
            Req::delete("/subscriptions?project=uwb")
                .agent("mac:orch-ad")
                .key(&app.fresh_key()),
        )
        .await;
    again.expect(StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn an_event_names_the_caller_and_its_machine_never_the_body() {
    let app = App::new();
    app.project().await;
    let created = app
        .send(
            Req::write(
                Method::Post,
                "/tasks",
                &json!({"project": "uwb", "title": "From the PC"}),
            )
            .debian("debian:builder")
            .key("\"d1\""),
        )
        .await;
    created.expect(StatusCode::CREATED);
    let task = id("uwb-1");
    let events = app.get(&format!("/tasks/{task}?events=true")).await.json()["events"].clone();
    assert_eq!(events[0]["verb"], "created");
    assert_eq!(events[0]["actor"], json!({"agent": "debian:builder"}));
    let event = events[0]["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(
        app.store.event_machine(&event),
        Some("debian".parse().unwrap())
    );

    // A body can't name an actor or a machine: the field isn't there to send.
    for forged in [
        json!({"actor": "mac:boss"}),
        json!({"machine": "mac"}),
        json!({"agent": "mac:boss"}),
    ] {
        let mut body = json!({"project": "uwb", "title": "Forged"});
        body.as_object_mut()
            .unwrap()
            .extend(forged.as_object().unwrap().clone());
        app.post("/tasks", &body)
            .await
            .expect_problem(ExitCode::BadInput);
    }
}

#[tokio::test]
async fn an_agent_is_recorded_on_its_first_request_with_what_it_reports() {
    let app = App::new();
    app.project().await;
    app.send(
        Req::get("/projects")
            .agent("mac:w-build-3")
            .header("muster-agent-kind", "codex")
            .header("muster-agent-model", "gpt-5.6")
            .header("muster-agent-launcher", "muster-run")
            .header("muster-agent-run", "run-7"),
    )
    .await
    .expect(StatusCode::OK);
    let recorded = app.store.agent(&"mac:w-build-3".parse().unwrap()).unwrap();
    assert_eq!(recorded.kind, muster_core::AgentKind::Codex);
    assert_eq!(recorded.model.as_deref(), Some("gpt-5.6"));
    assert_eq!(recorded.launcher.as_deref(), Some("muster-run"));
    assert_eq!(recorded.run.as_deref(), Some("run-7"));
    let kind = |agent: &str| app.store.agent(&agent.parse().unwrap()).unwrap().kind;
    // A named agent that names no kind is some other agent; only the unnamed agent at a
    // terminal, `<machine>:human`, is a person.
    app.send(Req::get("/projects").agent("mac:someone")).await;
    assert_eq!(kind("mac:someone"), muster_core::AgentKind::Other);
    app.send(Req::get("/projects").agent("mac:human")).await;
    assert_eq!(kind("mac:human"), muster_core::AgentKind::Human);
    // `other` is a kind a request may name.
    app.send(
        Req::get("/projects")
            .agent("mac:bot")
            .header("muster-agent-kind", "other"),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(kind("mac:bot"), muster_core::AgentKind::Other);
    // So is `agy`, an Antigravity worker.
    app.send(
        Req::get("/projects")
            .agent("mac:a1")
            .header("muster-agent-kind", "agy"),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(kind("mac:a1"), muster_core::AgentKind::Agy);
}

#[tokio::test]
async fn events_say_they_are_not_built_rather_than_pretend() {
    let app = App::new();
    // R4 serves the event feed from the notifier's read (ADR 0004).
    let events = app.get("/events?limit=5").await;
    events.expect_problem(ExitCode::Unreachable);
    assert!(
        events.problem().detail().contains("R4"),
        "{}",
        events.text()
    );
}

/// Each write that changes a task's text, or may add a note to it, hands the task to the search
/// index's keeper once the store has committed it (docs/search-index.md, GitHub #455): create,
/// edit, a note, a release with a note, close, block and reopen. One that changes no text, a
/// claim or a renewal, hands nothing over, and nor does a write the store refused.
#[tokio::test]
async fn each_write_to_a_task_s_text_hands_the_task_to_the_search_index() {
    let app = App::new();
    app.project().await;
    let handed = || app.state.search().handed();
    let task = app.task("Relay restart").await;
    assert_eq!(handed(), std::slice::from_ref(&task));
    // A create sent again with its key: the replay hands the first request's task over too,
    // which the first request may not have done yet when the replay answers.
    let create = Req::write(
        Method::Post,
        "/tasks",
        &json!({"project": "uwb", "title": "Antenna check"}),
    )
    .key("\"create-again\"");
    let first = app.send(create.clone()).await;
    first.expect(StatusCode::CREATED);
    let created: TaskId = first.json()["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(handed(), std::slice::from_ref(&created));
    app.send(create).await.expect(StatusCode::CREATED);
    assert_eq!(handed(), std::slice::from_ref(&created), "the replay");
    app.patch(
        &format!("/tasks/{task}"),
        &json!({"body": "after the outage"}),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(handed(), std::slice::from_ref(&task));
    app.post(
        &format!("/tasks/{task}/notes"),
        &json!({"body": "relay back", "kind": "progress"}),
    )
    .await
    .expect(StatusCode::CREATED);
    assert_eq!(handed(), std::slice::from_ref(&task));

    let token = app.claim("mac:w1", &task).await;
    app.post(&format!("/tasks/{task}/renew"), &json!({"token": token}))
        .await
        .expect(StatusCode::OK);
    assert_eq!(handed(), []);
    app.post(
        &format!("/tasks/{task}/release"),
        &json!({"token": token, "note": "back to you", "note_kind": "report"}),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(handed(), std::slice::from_ref(&task));

    let token = app.claim("mac:w1", &task).await;
    app.post(
        &format!("/tasks/{task}/block"),
        &json!({"token": token, "on": "person", "reason": "waiting on the radio"}),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(handed(), std::slice::from_ref(&task));
    app.post(&format!("/tasks/{task}/unblock"), &json!({}))
        .await
        .expect(StatusCode::OK);
    let _ = handed();
    let token = app.claim("mac:w1", &task).await;
    app.post(
        &format!("/tasks/{task}/close"),
        &json!({"token": token, "outcome": "done", "report": "all done"}),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(handed(), std::slice::from_ref(&task));
    app.post(
        &format!("/tasks/{task}/reopen"),
        &json!({"why": "the relay failed again"}),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(handed(), std::slice::from_ref(&task));

    // Refused: a note on a task that doesn't exist.
    app.post(
        "/tasks/uwb-99/notes",
        &json!({"body": "x", "kind": "progress"}),
    )
    .await
    .expect_problem(ExitCode::NotFound);
    assert_eq!(handed(), []);
}
