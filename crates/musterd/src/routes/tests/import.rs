//! File semantics through the authenticated router, with the same store API as production.

use core::num::NonZeroU32;
use std::time::Duration;

use super::super::import::{MAX_PROCEDURE_LINE, MAX_PROJECTS};
use super::{App, Req, agent, config, id};
use axum::http::StatusCode;
use muster_api::Method;
use muster_core::{ExitCode, Outcome, RunEnd, SearchText, Status};
use muster_store::Store;
use serde_json::{Value, json};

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
        json!({"tasks":2,"links":1,"notes":1,"procedures":0,"skipped_links":[]})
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

/// An import keeps the creator its file gives, as it keeps a note's author, and one the file
/// lacks (an export from before creators were recorded) stays absent: never the importer.
#[tokio::test]
async fn an_import_keeps_a_tasks_creator_and_invents_none() {
    for creator in [Some("debian:opener"), None] {
        let app = App::new();
        let lines = EXPORT.lines().map(|line| {
            let mut line: Value = serde_json::from_str(line).unwrap();
            if line["record"] == "task" {
                line.as_object_mut().unwrap().remove("created_by");
                if let Some(creator) = creator {
                    line["created_by"] = json!(creator);
                }
            }
            line.to_string()
        });
        let file = lines.collect::<Vec<_>>().join("\n");
        app.send(request(&app, &file)).await.expect(StatusCode::OK);
        let task = app.store.task(&id("uwb-1")).await.unwrap();
        assert_eq!(task.created_by, creator.map(agent));
        let shown = app.get("/tasks/uwb-1").await.json();
        assert_eq!(
            shown["task"].get("created_by"),
            creator.map(|c| json!(c)).as_ref()
        );
    }
}

/// A note's source and both new kinds go through an export's lines and back; a line whose text
/// was withheld, and a second note of one source on a task, are refused at their line.
#[tokio::test]
async fn an_import_keeps_a_notes_source_and_refuses_a_withheld_text() {
    let note = |task: &str, kind: &str, more: Value| {
        let mut line = json!({"record": "note", "task": task, "author": "mac:reporter",
            "kind": kind, "body": "text", "created_at": "2026-12-29T22:10:00Z"});
        line.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        line.to_string()
    };
    let lines = [
        note("uwb-1", "comment", json!({"source": "s"})),
        note("uwb-1", "outside", json!({"source": "t"})),
        // The same source on another task is another note.
        note("uwb-2", "outside", json!({"source": "s"})),
    ];
    let app = App::new();
    let file = format!("{EXPORT}{}", lines.join("\n"));
    app.send(request(&app, &file)).await.expect(StatusCode::OK);
    let exported = app.get("/export").await.text();
    for line in &lines {
        let line: Value = serde_json::from_str(line).unwrap();
        assert!(
            exported
                .lines()
                .any(|l| serde_json::from_str::<Value>(l).unwrap() == line),
            "{line}: {exported}"
        );
    }

    for (line, why) in [
        (
            note("uwb-1", "outside", json!({"source": "u", "withheld": true})),
            "withheld",
        ),
        (
            note("uwb-1", "finding", json!({"source": "s"})),
            "same source",
        ),
    ] {
        let app = App::new();
        let problem = app
            .send(request(&app, &format!("{file}\n{line}")))
            .await
            .expect_problem(ExitCode::BadInput);
        let detail = problem.detail();
        assert!(
            detail.contains("line 9:") && detail.contains(why),
            "{detail}"
        );
        assert_eq!(app.store.projects().await.unwrap(), []);
    }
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
        json!({"tasks":2,"links":2,"notes":1,"procedures":0,"skipped_links":[]})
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

/// As many as the limit are imported, and one more is refused at its line, before the store
/// writes any.
#[tokio::test]
async fn import_caps_the_number_of_projects_before_writing() {
    let app = App::new();
    let mut project: Value = serde_json::from_str(EXPORT.lines().next().unwrap()).unwrap();
    project["repos"] = json!([]);
    let mut projects = |count: usize| -> String {
        let line = |n: usize| {
            project["key"] = json!(format!("p{n}"));
            format!("{project}\n")
        };
        (1..=count).map(line).collect()
    };
    let over = projects(MAX_PROJECTS + 1);
    let refused = app.send(request(&app, &over)).await;
    let problem = refused.expect_problem(ExitCode::BadInput);
    let says = format!(
        "line {}: an import takes at most {MAX_PROJECTS} projects",
        MAX_PROJECTS + 1
    );
    assert_eq!(problem.detail(), says);
    assert_eq!(app.store.projects().await.unwrap(), []);
    let full = projects(MAX_PROJECTS);
    app.send(request(&app, &full)).await.expect(StatusCode::OK);
    assert_eq!(app.store.projects().await.unwrap().len(), MAX_PROJECTS);
}

#[tokio::test]
async fn import_caps_the_events_of_one_commit() {
    let app = App::new();
    let note = EXPORT.lines().nth(4).unwrap();
    let file = format!("{note}\n").repeat(60_001);
    let refused = app.send(request(&app, &file)).await;
    let problem = refused.expect_problem(ExitCode::BadInput);
    assert!(problem.detail().contains("line 60001:"), "{problem:?}");
}

#[tokio::test]
async fn import_counts_two_history_entries_for_each_link() {
    let app = App::new();
    let link = EXPORT.lines().nth(3).unwrap();
    let file = format!("{link}\n").repeat(30_001);
    let refused = app.send(request(&app, &file)).await;
    let problem = refused.expect_problem(ExitCode::BadInput);
    assert!(
        problem.detail().contains("line 30001:") && problem.detail().contains("history"),
        "{problem:?}"
    );
}

/// A link that puts a task already in the database under one of the file's writes a `placed` event
/// too, and whether the task is there isn't known yet. The file's own project may come last.
#[tokio::test]
async fn import_counts_three_history_entries_for_a_link_over_another_projects_task() {
    let app = App::new();
    let project = EXPORT.lines().next().unwrap();
    let links = |count: usize, from: &str, to: &str| {
        let link = json!({"record":"link","kind":"parent_of","from":from,"to":to});
        format!("{link}\n").repeat(count)
    };
    let over = |count| links(count, "uwb-1", "web-1");
    let missing = "missing task uwb-1";
    let three =
        "three if it puts a task of a project that isn't in the file under one of the file's";
    for (file, why) in [
        (format!("{project}\n{}", over(20_001)), three),
        (format!("{}{project}", over(20_001)), three),
        // At the limit it is refused for the tasks it lacks.
        (format!("{project}\n{}", over(20_000)), missing),
        // The file's own task under another project's writes two.
        (
            format!("{project}\n{}", links(20_001, "web-1", "uwb-1")),
            missing,
        ),
    ] {
        let refused = app.send(request(&app, &file)).await;
        let problem = refused.expect_problem(ExitCode::BadInput);
        assert!(problem.detail().contains(why), "{why}: {problem:?}");
    }
}

// ---- Procedures -----------------------------------------------------------------------------

/// A project whose task 1 follows `pr` and awaits its audit, task 2, which its auditor holds;
/// whose task 3 is a void audit of an ended run, task 4; and whose task 5 has two decisions.
fn with_runs() -> Vec<Value> {
    let at = "2026-12-13T00:00:00Z";
    let task = |n: u32, more: Value| {
        let mut line = json!({
            "record": "task", "schema": "muster.task/1", "id": format!("uwb-{n}"),
            "title": format!("Task {n}"), "body": "", "kind": "task", "priority": 2,
            "status": "open", "labels": [], "acceptance": [], "files": [], "claim_epoch": 0,
            "rev": 1, "created_at": at, "updated_at": at
        });
        for (key, value) in more.as_object().unwrap() {
            line[key] = value.clone();
        }
        line
    };
    let run = |more: Value| {
        let head = "a".repeat(40);
        let mut run = json!({
            "name": "pr", "version": 2, "step": "audit", "since": at, "round": 1,
            "rounds": {"build": 1, "audit": 1}, "head": head, "heads": [head],
            "start": {"issue": 545},
            "evidence": {"build": {"fields": {"head": head}, "by": "mac:w", "at": at, "round": 1}},
            "report": "built", "authors": ["mac:w"], "breaches": 0
        });
        for (key, value) in more.as_object().unwrap() {
            run[key] = value.clone();
        }
        run
    };
    let held = json!({"agent": "mac:a", "epoch": 1, "claimed_at": at, "lease_until": at});
    let audit = |of: &str| {
        json!({"status": "in_progress", "claim": held, "claim_epoch": 1,
               "serves": {"task": of, "step": "audit", "round": 1}})
    };
    let decision = |n: u32| {
        json!({"n": n, "question": "Which?", "options": ["a"], "to": "person", "by": "mac:w",
               "at": at})
    };
    let mut answered = decision(1);
    answered["answer"] = json!("a");
    answered["answered_by"] = json!("mac:human");
    answered["answered_at"] = json!(at);
    vec![
        json!({"record": "project", "key": "uwb", "name": "UWB", "repos": [], "next_number": 9,
               "created_at": at}),
        json!({"record": "procedure", "project": "uwb", "name": "pr", "version": 2,
        "defined_by": "mac:orch", "defined_at": at, "definition": {
            "name": "pr", "head": "head", "on_new_head": "audit",
            "start": {"evidence": {"issue": "int"}},
            "step": [
                {"name": "build", "kind": "work", "evidence": {"head": "sha"},
                 "next": "audit"},
                {"name": "audit", "kind": "task", "on_fail": "build",
                 "task": {"title": "Audit {title}", "body": "", "exclude": "authors"}}
            ]}}),
        task(1, json!({"procedure": run(json!({"awaits": "uwb-2"}))})),
        task(2, audit("uwb-1")),
        task(3, audit("uwb-4")),
        task(4, json!({"procedure": run(json!({"ended": "detached"}))})),
        task(5, json!({"decisions": [answered, decision(2)]})),
    ]
}

fn jsonl(lines: &[Value]) -> String {
    let lines: Vec<String> = lines.iter().map(ToString::to_string).collect();
    lines.join("\n")
}

#[tokio::test]
async fn an_import_keeps_runs_and_decisions_and_closes_a_void_audit_nobody_holds() {
    let app = App::new();
    // References are checked against the whole file, whatever the order of its lines.
    let backwards: Vec<Value> = with_runs().into_iter().rev().collect();
    let report = app.send(request(&app, &jsonl(&backwards))).await;
    report.expect(StatusCode::OK);
    assert_eq!(
        report.json(),
        json!({"tasks":5,"links":0,"notes":0,"procedures":1,"skipped_links":[]})
    );
    let task = async |n: u32| app.store.task(&id(&format!("uwb-{n}"))).await.unwrap();
    let run = task(1).await.procedure.unwrap();
    assert_eq!((run.step.as_str(), run.version), ("audit", 2));
    assert_eq!(run.awaits, Some(id("uwb-2")));
    assert_eq!(task(2).await.status(), Status::Open, "its round is live");
    let void = task(3).await;
    assert_eq!(void.state().closure().unwrap().outcome, Outcome::Superseded);
    assert_eq!(void.claim_epoch().get(), 1);
    assert_eq!(task(5).await.decisions.len(), 2);

    let after = async |n: u32| -> Vec<(String, Value)> {
        let events = app.store.events(&id(&format!("uwb-{n}"))).await.unwrap();
        let events = events.into_iter();
        events
            .map(|e| (e.verb.as_str().to_owned(), e.after.unwrap()))
            .collect()
    };
    let event = |verb: &str, after: Value| (verb.to_owned(), after);
    assert_eq!(
        after(1).await,
        [
            event(
                "created",
                json!({"status": "open", "claim_epoch": 0, "imported": true})
            ),
            event(
                "procedure_started",
                json!({"step": "audit", "round": 1, "ended": null, "imported": true})
            ),
        ]
    );
    assert_eq!(after(3).await[0].1["status"], "closed");
    assert_eq!(after(4).await[1].1["ended"], "detached");
    assert_eq!(
        after(5).await[1],
        event(
            "decision_raised",
            json!({"decisions": [{"n": 1, "answered": true}, {"n": 2, "answered": false}],
                   "imported": true})
        )
    );
}

/// One wrong line refuses the whole file, naming the line and why.
#[tokio::test]
#[expect(clippy::too_many_lines, reason = "a table of one wrong line each")]
async fn an_import_refuses_a_run_its_definition_or_its_audit_that_doesnt_add_up() {
    let sound = with_runs();
    let refused = async |lines: &[Value], line: usize, why: &str| {
        let app = App::new();
        let problem = app
            .send(request(&app, &jsonl(lines)))
            .await
            .expect_problem(ExitCode::BadInput);
        let detail = problem.detail();
        assert!(
            detail.contains(&format!("line {line}:")) && detail.contains(why),
            "wants line {line}, {why}: {detail}"
        );
        assert_eq!(app.store.projects().await.unwrap(), []);
    };
    // Each change of one line: which, where, to what; then the line refused and why.
    for (at, pointer, value, line, why) in [
        // The definition.
        (2, "/project", json!("web"), 2, "missing project web"),
        (2, "/name", json!("other"), 2, "holds the definition of pr"),
        (2, "/version", json!(0), 2, "versions count from 1"),
        (
            2,
            "/version",
            json!(1),
            3,
            "uwb-1 follows procedure pr version 2, whose definition is missing",
        ),
        (
            2,
            "/definition/step/0/kind",
            json!("later"),
            2,
            "unknown variant `later`",
        ),
        (
            2,
            "/definition/step/1/task/exclude",
            json!("nobody"),
            2,
            "unknown variant `nobody`",
        ),
        (
            2,
            "/definition/step/0/evidence/head",
            json!("later"),
            2,
            "unknown variant `later`",
        ),
        (
            2,
            "/definition/step/0/next",
            json!("gone"),
            2,
            "procedure pr: unknown step gone",
        ),
        // The run.
        (
            3,
            "/procedure/version",
            json!(3),
            3,
            "version 3, whose definition is missing",
        ),
        (3, "/procedure/step", json!("gone"), 3, "no step gone"),
        (3, "/procedure/round", json!(2), 3, "the round of audit"),
        (
            3,
            "/procedure/start",
            json!({}),
            3,
            "the evidence of [start]",
        ),
        (
            3,
            "/procedure/awaits",
            Value::Null,
            3,
            "the run of uwb-1: it awaits no task at audit",
        ),
        (
            3,
            "/procedure/awaits",
            json!("uwb-8"),
            3,
            "missing task uwb-8",
        ),
        (
            3,
            "/procedure/awaits",
            json!("web-1"),
            3,
            "missing task web-1",
        ),
        (
            3,
            "/procedure/awaits",
            json!("uwb-5"),
            3,
            "awaits uwb-5, which doesn't serve it",
        ),
        (
            3,
            "/procedure/awaits",
            json!("uwb-3"),
            3,
            "awaits uwb-3, which doesn't serve it",
        ),
        (
            6,
            "/procedure/ended",
            json!("later"),
            6,
            "unsupported value \"later\"",
        ),
        // The task it serves.
        (5, "/serves/task", json!("uwb-8"), 5, "missing task uwb-8"),
        (5, "/serves/task", json!("web-1"), 5, "missing task web-1"),
        (
            4,
            "/serves/round",
            json!(2),
            3,
            "awaits uwb-2, which doesn't serve it",
        ),
        (
            4,
            "/serves/step",
            json!("build"),
            3,
            "awaits uwb-2, which doesn't serve it",
        ),
        // The decisions.
        (
            7,
            "/decisions/1/n",
            json!(1),
            7,
            "decision 1 is out of order",
        ),
        (7, "/decisions/1/question", json!(""), 7, "needs a question"),
        (
            7,
            "/decisions/0/answered_by",
            Value::Null,
            7,
            "decision 1 is only part answered",
        ),
    ] {
        let mut lines = sound.clone();
        *lines[at - 1].pointer_mut(pointer).unwrap() = value;
        refused(&lines, line, why).await;
    }
    // A field of a definition that this build doesn't know may be a gate it can't enforce, so
    // it is refused wherever it is, as `define` refuses it, and never dropped.
    for at in [
        "/definition",
        "/definition/start",
        "/definition/step/0",
        "/definition/step/1/task",
    ] {
        let mut lines = sound.clone();
        lines[1].pointer_mut(at).unwrap()["approvals"] = json!(2);
        refused(&lines, 2, "unknown field `approvals`").await;
    }
    // A closed task's run has ended.
    let mut lines = sound.clone();
    lines[2]["status"] = json!("closed");
    lines[2]["outcome"] = json!("wontfix");
    refused(&lines, 3, "it is live, and its task is closed").await;
    let mut lines = sound.clone();
    lines[6]["decisions"] = (1..=21)
        .map(|n| {
            let mut decision = sound[6]["decisions"][1].clone();
            decision["n"] = json!(n);
            decision
        })
        .collect();
    refused(&lines, 7, "at most 20 decisions").await;
    // The same definition again is skipped; another one of its version refuses the file.
    let mut lines = sound.clone();
    lines.push(sound[1].clone());
    let app = App::new();
    let report = app.send(request(&app, &jsonl(&lines))).await;
    assert_eq!(report.expect(StatusCode::OK).json()["procedures"], 1);
    lines[7]["definition"]["description"] = json!("another");
    refused(&lines, 8, "already exists with another definition").await;
    lines[7]["definition"]["description"] = json!("x".repeat(MAX_PROCEDURE_LINE));
    refused(&lines, 8, "a procedure takes at most").await;
}

/// A held task whose run is at a round its audit doesn't serve is void however the audit
/// stands, and a run that a void audit follows is abandoned with it, down to the last.
#[tokio::test]
async fn a_void_audits_own_run_is_abandoned_and_its_audit_closed_too() {
    let app = App::new();
    let mut lines = with_runs();
    // Task 3, void, follows a run of its own that awaits task 2.
    let own = lines[2].as_object_mut().unwrap().remove("procedure");
    lines[4]["procedure"] = own.unwrap();
    lines[3]["serves"]["task"] = json!("uwb-3");
    app.send(request(&app, &jsonl(&lines)))
        .await
        .expect(StatusCode::OK);
    for n in ["uwb-2", "uwb-3"] {
        let task = app.store.task(&id(n)).await.unwrap();
        let closure = task.state().closure().unwrap();
        assert_eq!(closure.outcome, Outcome::Superseded, "{n}");
    }
    let run = app.store.task(&id("uwb-3")).await.unwrap();
    let run = run.procedure.unwrap();
    assert_eq!((run.ended, run.awaits), (Some(RunEnd::Abandoned), None));
    let events = app.store.events(&id("uwb-3")).await.unwrap();
    assert_eq!(events[1].after.as_ref().unwrap()["ended"], "abandoned");
}

#[tokio::test]
async fn import_counts_a_run_and_its_decisions_as_history_entries() {
    let app = App::new();
    let mut line = with_runs().swap_remove(6);
    line["procedure"] = with_runs()[5]["procedure"].clone();
    // Three entries a task: 10,000 tasks take 30,000, and 30,000 notes the rest.
    let note = EXPORT.lines().nth(4).unwrap();
    let file = format!("{line}\n").repeat(10_000) + &format!("{note}\n").repeat(30_001);
    let refused = app.send(request(&app, &file)).await;
    let problem = refused.expect_problem(ExitCode::BadInput);
    assert!(
        problem.detail().contains("line 40001:") && problem.detail().contains("history"),
        "{problem:?}"
    );
}
