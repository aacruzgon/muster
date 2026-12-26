//! `POST /v1/import` of a Beads file and of a Markdown plan, through the router.

use axum::http::StatusCode;
use futures_util::FutureExt as _;
use muster_api::Method;
use muster_core::ExitCode;
use serde_json::{Value, json};

use super::{App, Reply, Req, id};

const BEADS: &str = include_str!("../../../../../tests/fixtures/import/beads.jsonl");
const PLAN: &str = include_str!("../../../../../tests/fixtures/import/plan.md");

async fn import(app: &App, query: &str, body: &str) -> Reply {
    let request = Req::new(Method::Post, &format!("/import{query}"))
        .key(&app.fresh_key())
        .raw(body);
    app.send(request).await
}

/// The refusal of `body`, which has to have written nothing.
async fn refusal(query: &str, body: &str) -> String {
    let app = App::new();
    let refused = import(&app, query, body).await;
    let detail = refused
        .expect_problem(ExitCode::BadInput)
        .detail()
        .to_owned();
    assert_eq!(exported(&app).await, Vec::<Value>::new(), "{detail}");
    detail
}

/// Every line of the export.
async fn exported(app: &App) -> Vec<Value> {
    let reply = app.get("/export").await;
    reply.expect(StatusCode::OK);
    core::str::from_utf8(&reply.bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Each task as `number kind status title`.
fn tasks(lines: &[Value]) -> Vec<String> {
    let text = |v: &Value| v.as_str().unwrap().to_owned();
    lines
        .iter()
        .filter(|line| line["record"] == "task")
        .map(|t| {
            let number = text(&t["id"]);
            let number = number.rsplit_once('-').unwrap().1;
            let (kind, status, title) = (text(&t["kind"]), text(&t["status"]), text(&t["title"]));
            format!("{number} {kind} {status} {title}")
        })
        .collect()
}

/// Each link as `from kind to`, by number, sorted.
fn links(lines: &[Value]) -> Vec<String> {
    let number = |v: &Value| v.as_str().unwrap().rsplit_once('-').unwrap().1.to_owned();
    let mut found: Vec<String> = lines
        .iter()
        .filter(|line| line["record"] == "link")
        .map(|l| {
            let kind = l["kind"].as_str().unwrap();
            format!("{} {kind} {}", number(&l["from"]), number(&l["to"]))
        })
        .collect();
    found.sort();
    found
}

async fn imported(query: &str, body: &str) -> (App, Value, Vec<Value>) {
    let app = App::new();
    let reply = import(&app, query, body).await;
    reply.expect(StatusCode::OK);
    let lines = exported(&app).await;
    (app, reply.json(), lines)
}

/// The tasks and links of a plan.
async fn plan(text: &str) -> (Vec<String>, Vec<String>) {
    let (_, _, lines) = imported("?from=markdown&project=p", text).await;
    (tasks(&lines), links(&lines))
}

// ---- Beads ----------------------------------------------------------------------------------

#[tokio::test]
async fn a_beads_file_becomes_one_project_in_the_order_its_issues_were_made() {
    let (app, report, lines) = imported("?from=beads&project=relay", BEADS).await;
    assert_eq!(
        tasks(&lines),
        [
            "1 epic open Relay",
            "2 task closed Pick a ring buffer",
            "3 bug open Relay drops frames under load",
            "4 bug closed Frames lost",
            "5 task closed First relay plan",
            "6 task blocked Two relays",
            "7 chore open Tune the filter",
            "8 task blocked Wait for CI",
            "9 task blocked Order antennas",
            "10 task blocked Field test",
        ]
    );
    assert_eq!(
        links(&lines),
        [
            "1 parent_of 2",
            "1 parent_of 3",
            "1 parent_of 6",
            "2 blocks 3",
            "4 duplicates 3",
            "5 relates_to 1",
            "6 relates_to 2",
            "6 relates_to 3",
        ]
    );
    assert_eq!(
        report,
        json!({
            "tasks": 10, "links": 8, "notes": 1, "procedures": 0, "skipped_links": [],
            "left_out": [
                "1 agent, role and message records",
                "1 deleted issues",
                "1 ephemeral issues",
                "1 memories",
                "line 1: rl-9x2's blocks dependency on rl-gone, which isn't among the imported \
                 issues",
                "line 6: rl-9x2 as another parent of rl-ice: the tasks are linked as related",
            ],
        })
    );
    assert_eq!(lines[0]["key"], "relay");
    assert_eq!(lines[0]["name"], "relay");
    assert_eq!(lines[0]["next_number"], 11);

    let task = |n: usize| &lines[n];
    let bug = task(3);
    assert_eq!(bug["priority"], 0);
    assert_eq!(bug["labels"], json!(["radio"]));
    assert_eq!(
        bug["acceptance"],
        json!(["no drops at 40 tags", "a test that fails first"])
    );
    assert_eq!(
        bug["body"],
        "Seen at 40 tags.\n\n## Notes\n\nTry a larger ring.\n\nBeads issue rl-9x2; created \
         2026-10-02T09:00:00Z; created by ace; assignee relay/polecats/ace; external ref gh-9"
    );
    assert_eq!(bug.get("claim"), None);
    assert_eq!(task(2)["outcome"], "done");
    assert_eq!(task(2)["report"], "Picked the lock-free one.");
    assert_eq!(task(2)["labels"], json!(["spike"]));
    assert_eq!(task(4)["outcome"], "duplicate");
    assert_eq!(task(5)["outcome"], "superseded");
    assert_eq!(
        task(6)["blocked"],
        json!({"reason": "deferred in Beads, with no date", "on": "person",
               "since": "2026-10-06T09:00:00Z"})
    );
    assert_eq!(task(7)["defer_until"], "2099-01-01T00:00:00Z");
    assert_eq!(task(8)["blocked"]["on"], "external");
    assert_eq!(task(9)["blocked"]["reason"], "blocked in Beads");
    assert_eq!(task(10)["blocked"]["reason"], "status in-review in Beads");

    let notes: Vec<_> = lines.iter().filter(|l| l["record"] == "note").collect();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0]["author"], "mac:w1");
    assert_eq!(notes[0]["created_at"], "2026-10-02T14:30:00Z");
    assert_eq!(
        notes[0]["body"],
        "Beads comment by relay/crew/max:\n\nOnly on channel 9."
    );

    // Only work that Beads would hand out is ready: the bug's one blocker is closed.
    let ready = app.get("/ready?project=relay").await.json();
    let ready: Vec<_> = ready["tasks"].as_array().unwrap().iter().collect();
    assert_eq!(ready.len(), 1, "{ready:?}");
    assert_eq!(ready[0]["id"], "relay-3");
}

#[tokio::test]
async fn a_retried_beads_import_is_answered_from_the_first() {
    let app = App::new();
    let key = app.fresh_key();
    let request = |body: &str| {
        Req::new(Method::Post, "/import?from=beads&project=relay")
            .key(&key)
            .raw(body)
    };
    let first = app.send(request(BEADS)).await;
    let again = app.send(request(BEADS)).await;
    again.expect(StatusCode::OK);
    assert_eq!(first.bytes, again.bytes);
    // Another file under the same key isn't the same request.
    let other = app.send(request(BEADS.lines().next().unwrap())).await;
    assert_ne!(other.status, StatusCode::OK);
    // And another request finds the project there.
    let refused = import(&app, "?from=beads&project=relay", BEADS).await;
    let problem = refused.expect_problem(ExitCode::BadInput);
    assert!(problem.detail().contains("project relay already exists"));
}

#[tokio::test]
async fn a_beads_file_that_cant_be_read_is_refused_at_its_line() {
    let issue = |rest: &str| format!("\n{{\"id\":\"b-1\",\"title\":\"One\"{rest}}}\n");
    for (body, says) in [
        (
            "{\"id\":\"b-1\"}".to_owned(),
            "line 1: missing field `title`",
        ),
        ("\n<<<<<<< HEAD\n".to_owned(), "line 2: expected value"),
        (
            issue(",\"priority\":7"),
            "line 2: priority 7 is outside 0 to 4",
        ),
        (issue(",\"created_at\":\"soon\""), "line 2: "),
        (
            "{\"_type\":\"event\",\"id\":\"b-1\"}".to_owned(),
            "line 1: unknown Beads record \"event\"",
        ),
        (
            "{\"id\":\"b-1\",\"title\":\" \"}".to_owned(),
            "line 1: title is empty",
        ),
        (issue("").repeat(2), "line 4: duplicate issue b-1"),
        (
            issue(",\"dependencies\":[{\"depends_on_id\":\"b-1\",\"type\":\"blocks\"}]"),
            "line 2: a task can't link to itself",
        ),
        (
            "{\"id\":\"a\",\"title\":\"A\",\"dependencies\":[{\"depends_on_id\":\"b\",\
              \"type\":\"blocks\"}]}\n{\"id\":\"b\",\"title\":\"B\",\"dependencies\":\
              [{\"depends_on_id\":\"a\",\"type\":\"blocks\"}]}"
                .to_owned(),
            "line 2: link would close a cycle",
        ),
    ] {
        let detail = refusal("?from=beads&project=relay", &body).await;
        assert!(detail.contains(says), "{body}: {detail}");
    }
}

#[tokio::test]
async fn a_long_beads_title_is_cut_and_kept_whole_in_the_body() {
    let title = "word ".repeat(60);
    let line = json!({"id": "b-1", "title": title, "description": "Text."}).to_string();
    let (_, _, lines) = imported("?from=beads&project=b", &line).await;
    let cut = lines[1]["title"].as_str().unwrap();
    assert!(
        cut.chars().count() <= 200 && cut.ends_with("word…"),
        "{cut}"
    );
    let body = lines[1]["body"].as_str().unwrap();
    assert!(
        body.starts_with(&format!("{}\n\nText.\n\n", title.trim())),
        "{body}"
    );
}

#[tokio::test]
async fn the_limits_hold_for_a_beads_file() {
    let lines = |n: usize, rest: &str| -> String {
        (0..n)
            .map(|i| format!("{{\"id\":\"b-{i}\",\"title\":\"t\"{rest}}}\n"))
            .collect::<Vec<_>>()
            .concat()
    };
    let detail = refusal("?from=beads&project=b", &lines(10_001, "")).await;
    assert!(
        detail.contains("line 10001: an import takes at most 10000 tasks"),
        "{detail}"
    );
    let comment = "{\"author\":\"a\",\"text\":\"t\",\"created_at\":\"2026-10-01T09:00:00Z\"}";
    let comments = vec![comment; 10_000].join(",");
    let detail = refusal(
        "?from=beads&project=b",
        &lines(6, &format!(",\"comments\":[{comments}]")),
    )
    .await;
    assert!(
        detail.contains("line 6: an import writes at most 60000 history entries"),
        "{detail}"
    );
    // The report is cut too: a dependency on each of 150 absent issues.
    let absent: Vec<_> = (0..150)
        .map(|i| json!({"depends_on_id": format!("x-{i}"), "type": "blocks"}))
        .collect();
    let line = json!({"id": "b-1", "title": "t", "dependencies": absent}).to_string();
    let (_, report, _) = imported("?from=beads&project=b", &line).await;
    let left_out = report["left_out"].as_array().unwrap();
    assert_eq!(left_out.len(), 101);
    assert_eq!(left_out[100], "and 50 more");
}

// ---- Markdown -------------------------------------------------------------------------------

#[tokio::test]
async fn a_plan_becomes_epics_and_tasks_in_its_own_order() {
    let (app, report, lines) = imported("?from=markdown&project=relay", PLAN).await;
    assert_eq!(
        tasks(&lines),
        [
            "1 epic open Relay v2",
            "2 epic open Firmware",
            "3 task closed Pick a ring buffer",
            "4 task open Relay task",
            "5 epic open Checks",
            "6 task open Bench test",
            "7 task open Field test",
            "8 task open Sign off",
            "9 epic open Rollout",
            "10 task open Swap the first gateway",
        ]
    );
    assert_eq!(
        links(&lines),
        [
            "1 parent_of 2",
            "1 parent_of 9",
            "2 parent_of 3",
            "2 parent_of 4",
            "2 parent_of 5",
            "5 parent_of 6",
            "5 parent_of 7",
            "5 parent_of 8",
            "6 blocks 7",
            "7 blocks 8",
            "9 parent_of 10",
        ]
    );
    assert_eq!(
        report,
        json!({
            "tasks": 10, "links": 11, "notes": 0, "procedures": 0, "skipped_links": [],
            "left_out": [
                "line 5: \"Contents\", which has no tasks",
                "line 50: \"Background\", which has no tasks",
            ],
        })
    );
    assert_eq!(lines[0]["name"], "Relay v2");
    let body = |n: usize| lines[n]["body"].as_str().unwrap();
    assert_eq!(body(1), "Replace the relay, one gateway at a time.");
    assert_eq!(
        body(2),
        "It has to fit in 64 KiB.\n\n- Notes for whoever flashes it."
    );
    assert_eq!(lines[3]["outcome"], "done");
    assert_eq!(lines[3]["report"], "Checked off in the imported plan.");
    assert_eq!(body(3), "");
    assert_eq!(
        body(4),
        "**Relay task:** move frames off the interrupt\n([#40](https://example.com/40)).\n\n\
         Keep the old path behind a flag.\n\n```sh\n- [ ] not a task\n```"
    );
    assert_eq!(
        lines[4]["acceptance"],
        json!([
            "a host test (checked off in the plan)",
            "no drops at `40` tags"
        ])
    );
    assert_eq!(body(5), "Then wait a day.");
    assert_eq!(body(7), "Outside, with metal nearby.");
    assert_eq!(body(10), "At night.\n\n#### Order\n\n- Then flash it.");
    assert_eq!(lines[10]["acceptance"], json!(["back up its config"]));

    let ready = app.get("/ready?project=relay").await.json();
    let ready: Vec<_> = ready["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert_eq!(ready, ["relay-4", "relay-6", "relay-10"]);
    assert_eq!(app.store_task("relay-4").await, "Relay task");
}

#[tokio::test]
async fn numbered_steps_are_the_tasks_of_a_plan_with_no_checkbox() {
    let text = "Goal first.\n\n1. [Setup](#setup)\n\n## Setup\n\n1. Merge the branch.\n   Then tell \
                them.\n2. Add CI:\n   1. fmt\n   2. tests\n\n   - lint\n\n- a remark\n\n> 1. quoted\n\n\
                ## Notes\n\nNone.\n";
    let (_, report, lines) = imported("?from=markdown&project=p", text).await;
    assert_eq!(
        tasks(&lines),
        [
            "1 epic open Setup",
            "2 task open Merge the branch. Then tell them.",
            "3 task open Add CI:",
        ]
    );
    assert_eq!(
        links(&lines),
        ["1 parent_of 2", "1 parent_of 3", "2 blocks 3"]
    );
    assert_eq!(lines[0]["name"], "p", "no heading of level 1");
    assert_eq!(lines[1]["body"], "- a remark\n\n> 1. quoted");
    assert_eq!(lines[3]["body"], "1. fmt\n2. tests\n\n- lint");
    assert_eq!(
        report["left_out"],
        json!([
            "line 1: the text under no heading",
            "line 19: \"Notes\", which has no tasks"
        ])
    );
}

#[tokio::test]
async fn a_checkbox_anywhere_makes_checkboxes_the_only_tasks() {
    let (tasks, links) =
        plan("1. Read this\n2. Then this\n\n- Group\n  - [ ] a\n  - [ ] b\n").await;
    assert_eq!(tasks, ["1 task open a", "2 task open b"]);
    assert_eq!(links, Vec::<String>::new());
    // One in code is no checkbox.
    let (tasks, _) = plan("1. Write `- [ ] x`\n\n       - [ ] y\n\n```\n- [ ] z\n```\n").await;
    assert_eq!(tasks, ["1 task open Write `- [ ] x`"]);
}

#[tokio::test]
async fn a_section_all_checked_off_is_a_closed_epic() {
    let text =
        "# Plan\n## One\n- [x] a\n- [X] b\n## Two\n- [x] c\n### Deep\n- [ ] d\n## [x] Three\n";
    let (tasks, _) = plan(text).await;
    assert_eq!(
        tasks,
        [
            "1 epic open Plan",
            "2 epic closed One",
            "3 task closed a",
            "4 task closed b",
            "5 epic open Two",
            "6 task closed c",
            "7 epic open Deep",
            "8 task open d",
            "9 task closed Three",
        ]
    );
}

#[tokio::test]
async fn a_tasks_name_is_its_bold_beginning_only_when_it_is_set_off() {
    let text = "- [ ] **Opening:** cut in later\n- [ ] **`retrieve`** (api): weather\n\
                - [ ] **Claim** the task\n- [ ] **Voice** — softer\n- [ ] Use **bold:** here\n";
    let (tasks, _) = plan(text).await;
    assert_eq!(
        tasks,
        [
            "1 task open Opening",
            "2 task open `retrieve`",
            "3 task open Claim the task",
            "4 task open Voice",
            "5 task open Use bold: here",
        ]
    );
}

#[tokio::test]
async fn a_plan_with_line_ends_of_windows_and_a_byte_order_mark_reads_the_same() {
    let windows = format!("\u{feff}{}", PLAN.replace('\n', "\r\n"));
    let query = "?from=markdown&project=relay";
    let (_, report, lines) = imported(query, PLAN).await;
    let (_, windows_report, windows_lines) = imported(query, &windows).await;
    assert_eq!(report, windows_report);
    let strip = |lines: &[Value]| -> Vec<Value> {
        let keep = ["title", "body", "acceptance", "status"];
        lines
            .iter()
            .map(|l| keep.iter().map(|k| l[k].clone()).collect())
            .collect()
    };
    assert_eq!(strip(&lines), strip(&windows_lines));
}

#[tokio::test]
async fn a_plan_that_cant_be_imported_is_refused() {
    let query = "?from=markdown&project=p";
    for (body, says) in [
        ("", "the plan has no tasks"),
        ("# Plan\n\n- a\n- b\n", "a numbered step"),
        ("1. [x](#x)\n2. [y](#y)\n", "the plan has no tasks"),
        ("# Plan\n\n1.\n2. b\n", "line 3: title is empty"),
        ("#\n\n- [ ] a\n", "line 1: title is empty"),
    ] {
        let detail = refusal(query, body).await;
        assert!(detail.contains(says), "{body:?}: {detail}");
    }
    let deep = format!("a\n{} x\n", "> ".repeat(65));
    let detail = refusal(query, &deep).await;
    assert!(
        detail.contains("line 2: begins with more than 128"),
        "{detail}"
    );
    // A rule across the page is no nesting.
    let ruled = format!("1. a\n\n{}\n", "-".repeat(300));
    assert_eq!(plan(&ruled).await.0, ["1 task open a"]);

    let app = App::new();
    let bytes = Req::new(Method::Post, &format!("/import{query}"))
        .key(&app.fresh_key())
        .bytes(b"1. a\n2. \xff\n".to_vec());
    let refused = app.send(bytes).await;
    let problem = refused.expect_problem(ExitCode::BadInput);
    assert_eq!(problem.detail(), "line 2: the plan isn't UTF-8 text");
}

#[tokio::test]
async fn the_limits_hold_for_a_plan() {
    let query = "?from=markdown&project=p";
    let detail = refusal(query, &"- [ ] t\n".repeat(10_001)).await;
    assert!(detail.contains("line 10001: an import takes"), "{detail}");
    let app = App::new();
    let big = "x".repeat(muster_api::MAX_PLAN_BYTES + 1);
    let refused = import(&app, query, &big).await;
    assert_eq!(refused.status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn a_section_between_two_rules_keeps_its_tasks() {
    let text = "# P\n## A\n- [ ] a\n\n---\n## B\n- [ ] b\n\n---\n## C\n- [ ] c\n";
    let (found, _) = plan(text).await;
    let names = [
        "epic open P",
        "epic open A",
        "task open a",
        "epic open B",
        "task open b",
    ];
    assert_eq!(
        found[1..5].iter().map(|t| &t[2..]).collect::<Vec<_>>(),
        names[1..].to_vec(),
        "{found:?}"
    );
    // The same at the top of the file.
    for text in [
        "---\n## B\n- [ ] b\n\n---\n",
        "---\n## B\n- [ ] b\n---\n",
        "---\nNote: soon\n\n- [ ] b\n\n---\n",
    ] {
        let (found, _) = plan(text).await;
        assert!(found.last().unwrap().ends_with("task open b"), "{found:?}");
    }
    // Front matter there is only reported.
    let text = "---\ntags:\n- [ ] x\n---\n# P\n1. a\n";
    let (_, report, lines) = imported("?from=markdown&project=p", text).await;
    assert_eq!(tasks(&lines), ["1 epic open P", "2 task open a"]);
    assert_eq!(
        report["left_out"],
        json!(["line 1: the text under no heading"])
    );
}

#[tokio::test]
async fn a_line_that_nests_too_deeply_is_refused_whatever_its_markers() {
    for marker in ["1. ", "- 1) ", "> 1. ", "- ", "* ", "+\t", ">>", "  "] {
        let text = format!("- [ ] a\n{}b\n", marker.repeat(100));
        let detail = refusal("?from=markdown&project=p", &text).await;
        assert!(
            detail.contains("line 2: begins with more than 128"),
            "{detail}"
        );
    }
}

#[tokio::test]
async fn a_beads_file_over_the_task_limit_is_read_no_further() {
    let mut text: String = (0..10_001)
        .map(|i| format!("{{\"id\":\"b-{i}\",\"title\":\"t\"}}\n"))
        .collect::<Vec<_>>()
        .concat();
    text.push_str("not json\n");
    let detail = refusal("?from=beads&project=b", &text).await;
    assert!(
        detail.contains("line 10001: an import takes at most 10000 tasks"),
        "{detail}"
    );
}

#[tokio::test]
async fn a_beads_file_with_no_issues_creates_nothing() {
    for text in ["", "\n", "{\"_type\":\"memory\"}\n"] {
        let detail = refusal("?from=beads&project=b", text).await;
        assert!(detail.contains("no issues to import"), "{detail}");
    }
}

#[tokio::test]
async fn the_report_cuts_a_long_name_and_holds_no_control_character() {
    let id = format!("\u{1b}[31m{}", "i".repeat(100_000));
    let absent: Vec<_> = (0..100)
        .map(|i| json!({"depends_on_id": format!("x-{i}"), "type": "blocks"}))
        .collect();
    let line = json!({"id": id, "title": "t", "dependencies": absent}).to_string();
    let (_, report, _) = imported("?from=beads&project=b", &line).await;
    for what in report["left_out"].as_array().unwrap() {
        let what = what.as_str().unwrap();
        assert!(
            what.chars().count() < 400 && !what.contains(char::is_control),
            "{what:?}"
        );
    }
}

// ---- The parameters -------------------------------------------------------------------------

#[tokio::test]
async fn each_format_says_whether_it_takes_a_project() {
    let export = include_str!("../../../../../tests/golden/export.jsonl");
    for (query, body, says) in [
        ("?from=beads", BEADS, "names no project"),
        ("?from=markdown", PLAN, "names no project"),
        ("?project=uwb", export, "names its projects"),
        ("?from=muster&project=uwb", export, "names its projects"),
        ("?from=beads&project=Not%20A%20Key", BEADS, "project"),
        ("?from=csv&project=p", BEADS, "from"),
    ] {
        let detail = refusal(query, body).await;
        assert!(detail.contains(says), "{query}: {detail}");
    }
}

#[tokio::test]
async fn an_imported_file_comes_back_from_its_own_export() {
    for (query, body) in [
        ("?from=beads&project=relay", BEADS),
        ("?from=markdown&project=relay", PLAN),
    ] {
        let (app, _, lines) = imported(query, body).await;
        let text = String::from_utf8(app.get("/export").await.bytes).unwrap();
        let (_, _, again) = imported("", &text).await;
        assert_eq!(tasks(&lines), tasks(&again));
        assert_eq!(links(&lines), links(&again));
    }
}

impl App {
    /// The title of a stored task.
    async fn store_task(&self, task: &str) -> String {
        use muster_store::Store as _;
        let task = self.store.task(&id(task)).await.unwrap();
        task.title.as_str().to_owned()
    }
}

// ---- What #1013's audit found untested ------------------------------------------------------

/// Issues given as JSON, a line each.
fn issues(lines: &[Value]) -> String {
    lines
        .iter()
        .map(|l| format!("{l}\n"))
        .collect::<Vec<_>>()
        .concat()
}

fn on(kind: &str, other: &str) -> Value {
    json!({"type": kind, "depends_on_id": other})
}

#[tokio::test]
async fn beads_dependencies_that_wait_block_and_a_relation_is_linked_once() {
    let text = issues(&[
        json!({"id": "a", "title": "A", "dependencies": [on("relates-to", "b")]}),
        json!({"id": "b", "title": "B", "dependencies": [on("relates-to", "a")]}),
        json!({"id": "c", "title": "C", "dependencies": [on("waits-for", "a")]}),
        json!({"id": "d", "title": "D", "dependencies": [on("conditional-blocks", "a")]}),
    ]);
    let (_, report, lines) = imported("?from=beads&project=b", &text).await;
    assert_eq!(
        links(&lines),
        ["1 blocks 3", "1 blocks 4", "1 relates_to 2"]
    );
    assert_eq!(report["links"], 3);
}

#[tokio::test]
async fn a_beads_link_counts_two_history_entries() {
    // 10,000 tasks and 3 links each but for the first few: under the limit at one entry a link.
    let text: Vec<_> = (0..10_000)
        .map(|i: usize| {
            let on: Vec<_> = (1..=3)
                .filter_map(|back| Some(on("blocks", &format!("b-{}", i.checked_sub(back)?))))
                .collect();
            json!({"id": format!("b-{i}"), "title": "t", "dependencies": on})
        })
        .collect();
    let detail = refusal("?from=beads&project=b", &issues(&text)).await;
    assert!(detail.contains("at most 60000 history entries"), "{detail}");
}

#[tokio::test]
async fn a_beads_duplicate_of_an_absent_issue_is_superseded() {
    let text = issues(&[
        json!({"id": "a", "title": "A", "status": "closed", "dependencies": [on("duplicates", "x")]}),
        json!({"id": "t", "title": "T", "is_template": true}),
    ]);
    let (_, report, lines) = imported("?from=beads&project=b", &text).await;
    assert_eq!(tasks(&lines), ["1 task closed A"]);
    assert_eq!(lines[1]["outcome"], "superseded");
    assert_eq!(
        report["left_out"],
        json!([
            "1 templates",
            "line 1: a's duplicates dependency on x, which isn't among the imported issues"
        ])
    );
}

#[tokio::test]
async fn beads_criteria_are_a_lists_items_or_else_one_text() {
    for (text, expected) in [
        (
            "1. a\n   goes on\n\n2) b\n* [x] c",
            json!(["a goes on", "b", "c"]),
        ),
        ("- a\ngoes on", json!(["- a\ngoes on"])),
        ("It works.\n- really", json!(["It works.\n- really"])),
        (" \n", json!([])),
    ] {
        let line = json!({"id": "a", "title": "A", "acceptance_criteria": text}).to_string();
        let (_, _, lines) = imported("?from=beads&project=b", &line).await;
        assert_eq!(lines[1]["acceptance"], expected, "{text:?}");
    }
}

#[tokio::test]
async fn a_beads_body_ends_with_what_has_no_field_of_its_own() {
    let issue = json!({
        "id": "b-1", "title": "T", "status": "closed", "created_at": "2026-10-01T09:00:00Z",
        "created_by": "matt wilkie", "closed_at": "2026-10-02T09:00:00Z",
        "due_at": "2026-10-03T09:00:00Z",
    });
    // A byte order mark before the first line is no part of it.
    let text = format!("\u{feff}{issue}");
    let (_, _, lines) = imported("?from=beads&project=b", &text).await;
    assert_eq!(
        lines[1]["body"],
        "Beads issue b-1; created 2026-10-01T09:00:00Z; created by matt wilkie; closed \
         2026-10-02T09:00:00Z; due 2026-10-03T09:00:00Z"
    );
}

/// The creator is the one the file gives, if that is an agent. It is never the importer, and a
/// name that is no agent's isn't lost.
#[tokio::test]
async fn a_beads_creator_is_kept_and_never_the_importer() {
    for (given, creator, last) in [
        (json!("debian:opener"), Some("debian:opener"), ""),
        (json!(" debian:opener "), Some("debian:opener"), ""),
        (json!("matt wilkie"), None, "; created by matt wilkie"),
        (json!("relay/ace"), None, "; created by relay/ace"),
        (json!(""), None, ""),
        (Value::Null, None, ""),
    ] {
        let line = json!({"id": "b-1", "title": "T", "created_by": given}).to_string();
        let (app, _, lines) = imported("?from=beads&project=b", &line).await;
        let creator = creator.map(|name| json!(name));
        assert_eq!(lines[1].get("created_by"), creator.as_ref(), "{given}");
        assert_eq!(
            lines[1]["body"],
            format!("Beads issue b-1{last}"),
            "{given}"
        );
        let shown = app.get("/tasks/b-1").await.json();
        assert_eq!(shown["task"].get("created_by"), creator.as_ref(), "{given}");
    }
}

#[tokio::test]
async fn a_plans_tasks_have_no_creator() {
    let (_, _, lines) = imported("?from=markdown&project=p", PLAN).await;
    assert!(lines.len() > 2, "{lines:?}");
    for task in &lines[1..] {
        assert_eq!(task.get("created_by"), None, "{task}");
    }
}

/// Reading a file takes many times its size, so files are read one after another.
#[tokio::test(start_paused = true)]
async fn one_file_is_converted_at_a_time() {
    let app = App::new();
    let turn = app.state.conversions().turn().await.unwrap();
    for (query, body) in [
        ("?from=beads&project=b", BEADS),
        ("?from=markdown&project=p", PLAN),
    ] {
        let refused = import(&app, query, body).await;
        let detail = refused.expect_problem(ExitCode::Busy).detail().to_owned();
        assert!(detail.contains("too many files to import"), "{detail}");
    }
    assert_eq!(exported(&app).await, Vec::<Value>::new());
    // An export is only decoded.
    let export = include_str!("../../../../../tests/golden/export.jsonl");
    import(&app, "", export).await.expect(StatusCode::OK);
    // One that waits goes on when the turn comes free, and its own is free after it.
    let waiting = import(&app, "?from=beads&project=b", BEADS);
    let (reply, ()) = tokio::join!(waiting, async {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        drop(turn);
    });
    reply.expect(StatusCode::OK);
    import(&app, "?from=markdown&project=p", PLAN)
        .await
        .expect(StatusCode::OK);
}

#[tokio::test(start_paused = true)]
async fn a_conversion_holds_its_turn_until_it_ends() {
    let app = App::new();
    let gate = app.state.conversions();
    let free = || gate.turn().now_or_never().is_some_and(|turn| turn.is_ok());
    assert!(free());
    let during = gate.convert(|| Ok(free())).await.unwrap();
    assert!(!during, "another file could be converted meanwhile");
    assert!(free());
}

/// Each of these takes many times its size in memory, so it is refused as it is read: the line
/// after it is never reached.
#[tokio::test]
async fn a_beads_files_lists_are_bounded_as_they_are_read() {
    let labels = |id: usize, n: usize| json!({"id": format!("b-{id}"), "title": "t", "labels": vec!["l"; n]});
    let long = issues(&[labels(1, 10_001)]);
    let many: Vec<_> = (0..21).map(|id| labels(id, 10_000)).collect();
    let criteria = json!({"id": "b", "title": "t", "acceptance_criteria": "- a\n".repeat(200_001)});
    for (text, says) in [
        (
            long,
            "line 1: invalid length 10001, expected a list of at most 10000",
        ),
        (
            issues(&many),
            "line 21: a Beads file holds at most 200000 labels",
        ),
        (
            issues(&[criteria]),
            "line 1: a Beads file holds at most 200000 labels",
        ),
    ] {
        let detail = refusal("?from=beads&project=b", &(text + "not json\n")).await;
        assert!(detail.contains(says), "{detail}");
    }
    let (_, _, lines) = imported("?from=beads&project=b", &labels(1, 10_000).to_string()).await;
    assert_eq!(lines[1]["labels"], json!(["l"]));
}

/// A refusal quotes the file, which may hold anything.
#[tokio::test]
async fn a_refusal_is_cut_and_holds_no_control_character() {
    let long = format!("\u{1b}[31m{}", "x".repeat(100_000));
    let twice = json!({"id": long, "title": "t"});
    for text in [
        issues(&[json!({"id": "a", "title": "t", "created_at": long})]),
        issues(&[json!({"id": "a", "title": "t", "priority": long})]),
        issues(&[json!({"_type": long})]),
        issues(&[twice.clone(), twice]),
    ] {
        let detail = refusal("?from=beads&project=b", &text).await;
        assert!(
            detail.chars().count() < 500 && !detail.contains(char::is_control),
            "{detail:?}"
        );
    }
}

#[tokio::test]
async fn a_heading_reads_the_same_underlined_or_in_an_item() {
    let text = "Plan\n====\n\nWhy.\n\nPart one\n--------\n\n1. ## Step\n\n   How.\n2. b\n";
    let (_, _, lines) = imported("?from=markdown&project=p", text).await;
    assert_eq!(
        tasks(&lines),
        [
            "1 epic open Plan",
            "2 epic open Part one",
            "3 task open Step",
            "4 task open b"
        ]
    );
    assert_eq!(lines[0]["name"], "Plan");
    assert_eq!(lines[1]["body"], "Why.");
    assert_eq!(lines[2]["body"], "");
    assert_eq!(lines[3]["body"], "How.");
}
