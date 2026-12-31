//! The tasks a title looks like (docs/duplicate-tasks.md) through the routes: what a create's
//! answer names, that a lookup never fails a create or holds it up, and
//! `GET /v1/search?similar=true`. The index is the keeper's own, with the real analyzer.

use std::time::{Duration, Instant};

use axum::http::StatusCode;
use muster_api::{CreatedTaskView, TaskView};
use muster_core::ExitCode;
use muster_search::Builder;
use serde_json::{Value, json};

use super::indexed::indexed;
use super::{App, Reply, Req, id};
use crate::metrics::Counter;

/// A title, and one that is similar to it once [`fill`] has made its words rare.
const OLD: &str = "launchd-run nits from the relay review";
const NEW: &str = "launchd-run: nits from the relay's review";

/// Tasks that share no word with the tests' titles, so that those words are rare.
async fn fill(app: &App) {
    for word in ["alpha", "bravo", "charlie", "delta", "echo", "foxtrot"] {
        app.task(&format!("{word} {word}s")).await;
    }
}

async fn create(app: &App, title: &str) -> Reply {
    let reply = app
        .post("/tasks", &json!({"project": "uwb", "title": title}))
        .await;
    reply.expect(StatusCode::CREATED);
    reply
}

/// The ids an answer to a create names, in order; none when the field is left out.
fn named(reply: &Reply) -> Vec<String> {
    let similar = reply.json().get("similar").cloned();
    if let Some(similar) = &similar {
        assert_ne!(*similar, json!([]), "left out when there is none");
    }
    ids(similar.as_ref().unwrap_or(&Value::Null), "/id")
}

fn ids(tasks: &Value, at: &str) -> Vec<String> {
    let tasks = tasks.as_array().into_iter().flatten();
    tasks
        .map(|t| t.pointer(at).unwrap().as_str().unwrap().to_owned())
        .collect()
}

async fn close(app: &App, task: &str, outcome: &str) {
    let body = json!({"outcome": outcome});
    app.post(&format!("/tasks/{task}/close"), &body)
        .await
        .expect(StatusCode::OK);
}

/// `from` duplicates `to`.
async fn duplicates(app: &App, from: &str, to: &str) {
    let body = json!({"kind": "duplicates", "to": to});
    app.post(&format!("/tasks/{from}/links"), &body)
        .await
        .expect(StatusCode::CREATED);
}

fn looked(app: &App, result: &'static str) -> u64 {
    app.state.metrics().count(Counter::Similar(result))
}

async fn search(app: &App, title: &str, more: &str) -> Reply {
    let q = title.replace(' ', "%20").replace('#', "%23");
    app.get(&format!("/search?similar=true&q={q}{more}")).await
}

#[tokio::test]
async fn a_create_names_the_similar_tasks_and_changes_nothing_else() {
    let (app, _dir) = indexed(true).await;
    fill(&app).await;
    let old = create(&app, OLD).await;
    assert_eq!(named(&old), Vec::<String>::new());
    let old = old.json()["id"].as_str().unwrap().to_owned();

    let reply = create(&app, NEW).await;
    assert_eq!(
        reply.json()["similar"],
        json!([{"id": old, "title": OLD, "status": "open"}])
    );
    // An older CLI reads the answer as the task alone, and finds every field it knows.
    let task: TaskView = serde_json::from_slice(&reply.bytes).unwrap();
    let created: CreatedTaskView = serde_json::from_slice(&reply.bytes).unwrap();
    assert_eq!(created.task, task);
    let mut without = reply.json();
    without.as_object_mut().unwrap().remove("similar");
    assert_eq!(without, serde_json::to_value(&task).unwrap());
    assert_eq!(without["title"], NEW);
    assert_eq!(looked(&app, "found"), 1);
    assert_eq!(looked(&app, "none"), 7);
}

#[tokio::test]
async fn a_closed_task_is_named_with_its_outcome_and_three_at_most_the_most_similar_first() {
    let (app, _dir) = indexed(true).await;
    fill(&app).await;
    let words = "relay restart outage watchdog pylon";
    let (mut made, lengths) = (Vec::new(), [2, 5, 3, 4]);
    for n in lengths {
        let title: Vec<&str> = words.split(' ').take(n).collect();
        made.push(app.task(&title.join(" ")).await.to_string());
    }
    close(&app, &made[1], "wontfix").await;
    let reply = create(&app, words).await;
    // Every word shared, then all but one, then all but two: the fourth isn't named.
    assert_eq!(
        named(&reply),
        [made[1].as_str(), made[3].as_str(), made[2].as_str()]
    );
    let first = &reply.json()["similar"][0];
    assert_eq!(first["status"], "closed");
    assert_eq!(first["outcome"], "wontfix");
}

#[tokio::test]
async fn audits_other_projects_and_other_numbers_are_not_named() {
    let (app, _dir) = indexed(true).await;
    app.post("/projects", &json!({"key": "web", "name": "Web"}))
        .await
        .expect(StatusCode::CREATED);
    fill(&app).await;
    let make = async |project: &str, title: &str, labels: &[&str]| {
        let body = json!({"project": project, "title": title, "labels": labels});
        let reply = app.post("/tasks", &body).await;
        reply.expect(StatusCode::CREATED);
        reply
    };
    make("web", OLD, &[]).await;
    make("uwb", OLD, &["audit"]).await;
    assert_eq!(named(&create(&app, NEW).await), Vec::<String>::new());
    // Nor is an audit told of any, and its create doesn't look.
    let before = looked(&app, "found") + looked(&app, "none");
    assert_eq!(
        named(&make("uwb", NEW, &["audit"]).await),
        Vec::<String>::new()
    );
    assert_eq!(looked(&app, "found") + looked(&app, "none"), before);

    make("uwb", "nits after #863", &[]).await;
    assert_eq!(
        named(&create(&app, "nits after #812").await),
        Vec::<String>::new()
    );
    assert_eq!(named(&create(&app, "nits after #863 again").await).len(), 1);
}

#[tokio::test]
async fn a_replay_gets_the_first_answer_byte_for_byte() {
    let (app, _dir) = indexed(true).await;
    fill(&app).await;
    let old = app.task(OLD).await.to_string();
    let request = Req::write(
        muster_api::Method::Post,
        "/tasks",
        &json!({"project": "uwb", "title": NEW}),
    )
    .key("\"again\"");
    let first = app.send(request.clone()).await;
    assert_eq!(named(first.expect(StatusCode::CREATED)), [old.as_str()]);
    // By now another task is similar, and so is the one the request made.
    app.task("launchd-run nits from the relay review again")
        .await;
    let again = app.send(request).await;
    again.expect(StatusCode::CREATED);
    assert_eq!(again.bytes, first.bytes);

    // A first answer that named none stays without the field, though its own task matches now.
    let request = Req::write(
        muster_api::Method::Post,
        "/tasks",
        &json!({"project": "uwb", "title": "okapi sighting"}),
    )
    .key("\"none\"");
    let first = app.send(request.clone()).await;
    assert_eq!(first.json().get("similar"), None);
    assert_eq!(app.send(request).await.bytes, first.bytes);
}

#[tokio::test]
async fn a_closed_duplicate_gives_way_to_the_task_it_leads_to_named_once() {
    let (app, _dir) = indexed(true).await;
    fill(&app).await;
    // Two duplicates of one survivor, one of them through the other, and the survivor's own
    // title is similar too.
    let far = app.task(OLD).await.to_string();
    let near = app.task(&format!("{OLD} twice")).await.to_string();
    let survivor = app.task(&format!("{OLD} at last")).await.to_string();
    duplicates(&app, &far, &near).await;
    duplicates(&app, &near, &survivor).await;
    close(&app, &far, "duplicate").await;
    close(&app, &near, "duplicate").await;
    let reply = create(&app, NEW).await;
    assert_eq!(named(&reply), [survivor.as_str()]);
    assert_eq!(reply.json()["similar"][0]["status"], "open");
}

#[tokio::test]
async fn a_loop_of_closed_duplicates_ends_and_is_left_out_unless_it_has_a_way_out() {
    let (app, _dir) = indexed(true).await;
    fill(&app).await;
    let a = app.task(OLD).await.to_string();
    let b = app.task("okapi sighting").await.to_string();
    let c = app.task("zebra crossing").await.to_string();
    for (from, to) in [(&a, &b), (&b, &c), (&c, &a)] {
        duplicates(&app, from, to).await;
    }
    for task in [&a, &b, &c] {
        close(&app, task, "duplicate").await;
    }
    assert_eq!(named(&create(&app, NEW).await), Vec::<String>::new());
    assert_eq!((looked(&app, "failed"), looked(&app, "slow")), (0, 0));

    // A way out of the loop, to two tasks as near: the one with the lower id is named, though its
    // own title isn't similar.
    let low = app.task("walrus").await.to_string();
    let high = app.task("yak").await.to_string();
    duplicates(&app, &c, &high).await;
    duplicates(&app, &c, &low).await;
    let title = "launchd-run nits: the relay's review, once more";
    let names = named(&create(&app, title).await);
    assert!(names.contains(&low), "{names:?}");
    assert!(!names.contains(&high) && !names.contains(&a), "{names:?}");
}

#[tokio::test]
async fn a_create_goes_through_while_the_index_builds_or_with_none() {
    let (app, _dir) = indexed(false).await;
    app.task(OLD).await;
    assert_eq!(create(&app, NEW).await.json().get("similar"), None);
    assert_eq!(looked(&app, "building"), 2);

    let app = App::new();
    app.project().await;
    app.task(OLD).await;
    assert_eq!(create(&app, NEW).await.json().get("similar"), None);
    assert_eq!(looked(&app, "off"), 2);
}

#[tokio::test]
async fn a_create_waits_no_longer_than_the_lookups_limit() {
    let (app, dir) = indexed(false).await;
    let index = Builder::start(&dir.path().join("stuck")).unwrap();
    // The index serves, but never answers that it took in the writes before.
    app.state
        .search()
        .never_answers(index.finish(None).unwrap());
    let started = Instant::now();
    assert_eq!(create(&app, NEW).await.json().get("similar"), None);
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(250), "{took:?}");
    assert!(took < Duration::from_millis(2500), "{took:?}");
    assert_eq!(looked(&app, "slow"), 1);
}

#[tokio::test]
async fn a_search_for_similar_titles_lists_them_and_creates_nothing() {
    let (app, _dir) = indexed(true).await;
    fill(&app).await;
    let words = "relay restart outage watchdog pylon";
    let mut made = Vec::new();
    for n in [2, 3, 4, 5] {
        let title: Vec<&str> = words.split(' ').take(n).collect();
        made.push(app.task(&title.join(" ")).await.to_string());
    }
    made.reverse();
    let found = search(&app, words, "&project=uwb").await;
    let hits = found.expect(StatusCode::OK).json()["hits"].clone();
    // More than the three a create names, and each a whole task, matched in its title.
    assert_eq!(ids(&hits, "/task/id"), made);
    for hit in hits.as_array().unwrap() {
        assert_eq!(hit["matched"], json!(["title"]));
    }
    let two = search(&app, words, "&project=uwb&limit=2").await;
    assert_eq!(ids(&two.json()["hits"], "/task/id"), made[..2]);
    // An ordinary search wants every word.
    let every = app
        .get("/search?q=relay%20restart%20outage%20watchdog%20pylon&project=uwb&similar=false")
        .await;
    assert_eq!(ids(&every.json()["hits"], "/task/id"), made[..1]);
    let next = id(&made[0]).number.get() + 1;
    assert_eq!(app.task("one more").await.number.get(), next);
}

#[tokio::test]
async fn a_search_for_similar_titles_needs_a_project_and_an_index() {
    let (app, _dir) = indexed(true).await;
    let refused = search(&app, OLD, "").await;
    let refused = refused.expect_problem(ExitCode::BadInput);
    assert!(refused.detail().contains("project"), "{}", refused.detail());
    search(&app, OLD, "&project=nope")
        .await
        .expect_problem(ExitCode::NotFound);

    let (app, _dir) = indexed(false).await;
    let building = search(&app, OLD, "&project=uwb").await;
    let building = building.expect_problem(ExitCode::Unreachable);
    assert!(building.detail().contains("building"));

    let app = App::new();
    app.project().await;
    let off = search(&app, OLD, "&project=uwb").await;
    let off = off.expect_problem(ExitCode::Unreachable);
    // Why, and how to turn the index on.
    for says in ["keeps none", "set `search_index` in its musterd.toml"] {
        assert!(off.detail().contains(says), "{}", off.detail());
    }
}
