//! `verify` on databases larger than one answer: every check reads all of it, a page at a time
//! (docs/backup-and-recovery.md, "What `verify` reads").

use std::fmt::Write as _;
use std::time::Instant;

use futures_util::{TryStreamExt as _, stream};
use muster_core::ExitCode;
use muster_testkit::surreal::{
    DATABASE, NAMESPACE, Provision, ScratchConfig, ScratchServer, Storage,
};
use serde_json::json;

use super::verify::counts;
use super::{Rig, migrated, rows};
use crate::admin::sql::{Endpoint, Sql, SqlError};
use crate::admin::verify::{Manifest, VerifyError, check_history, sought, verify};
use crate::admin::{Admin, ROOT_USER};

/// How many tasks the crafted database holds: their ids alone are longer than [`ANSWER`].
const TASKS: u32 = 3500;
/// The longest answer `verify` reads of it.
const ANSWER: usize = 64 * 1024;
/// The task with more status events than an answer holds, and how many claims it had.
const BUSY: u32 = 5;
const CLAIMS: u32 = 750;

/// The ended run that every task has, of version `version` of its definition.
fn run(version: u32) -> String {
    format!(
        "{{ name: 'pr', version: {version}, step: 'build', since: '2026-11-24T12:00:00Z', round: 1, \
         rounds: {{ build: 1 }}, heads: [], start: {{}}, evidence: {{}}, authors: ['mac:a'], \
         breaches: 0, ended: 'done' }}"
    )
}

/// A task of `project`, sound beside [`history`], with `more` in place of what it says or after it.
fn task(project: &str, number: u32, rev: u32, more: &str) -> String {
    let status = if more.contains("status:") {
        ""
    } else {
        "status: 'open', "
    };
    format!(
        "{{ id: task:['{project}', {number}], project: project:{project}, title: 'crafted', \
         body: '', kind: 'task', priority: 2u8, {status}labels: {{,}}, acceptance: [], files: [], \
         rev: {rev}u32, created_at: time::now(), updated_at: time::now(), {more} }}"
    )
}

/// An event of a task, with the rest of its fields in `more`.
fn event((project, number): (&str, u32), rev: u32, verb: &str, more: &str) -> String {
    format!(
        "{{ id: event:['{project}', {number}, {rev}], task: task:['{project}', {number}], \
         task_rev: {rev}u32, task_seq: 0u16, actor: 'mac:a', machine: 'mac', verb: '{verb}', \
         at: time::now(), {more} }}"
    )
}

/// The creation of a task, and the start of a run that ended in `round`.
fn history(number: u32, round: u32) -> [String; 2] {
    let of = ("uwb", number);
    let after = format!("after: {{ step: 'build', round: {round}, ended: 'done' }}");
    [
        event(of, 1, "created", "after: { status: 'open' }"),
        event(of, 2, "procedure_started", &after),
    ]
}

/// Runs `INSERT INTO table [rows]` as an import would, some rows at a time. One that conflicts with
/// another at the same time wrote nothing, and is sent again.
async fn insert(server: &ScratchServer, table: &str, rows: &[String]) {
    for rows in rows.chunks(500) {
        let query = format!(
            "OPTION IMPORT; INSERT {table} [{}] RETURN NONE;",
            rows.join(", ")
        );
        while let Err(error) = server.sql(&query).await {
            let message = error.to_string();
            assert!(message.contains("can be retried"), "{table}: {message}");
        }
    }
}

/// [`TASKS`] tasks, each with a run and its events, and past the first pages one of each kind of
/// damage `verify` finds in them, beside tasks that only look damaged.
async fn craft(server: &ScratchServer) {
    let placed = |from: &str, to: &str| format!("before: {{ {from} }}, after: {{ {to} }}");
    let mut tasks = Vec::new();
    let mut events = Vec::new();
    for number in 1..=TASKS {
        let of = ("uwb", number);
        let (mut rev, mut more, mut round, mut version) = (2, String::new(), 1, 1);
        match number {
            // Serves 3004.
            10 => more.push_str("serves: { task: task:['uwb', 3004], step: 'build', round: 1 }, "),
            BUSY => {
                rev = 2 + 2 * CLAIMS;
                let _ = write!(more, "claim_epoch: {CLAIMS}u32, ");
            }
            3000 => more.push_str("status: 'closed', "),
            3001 => rev = 1,
            // Ahead of their events, all but the first with a reason: 3003 is blocked, 3004
            // served, 3005 under a parent, and 3006 what 3007 was moved out of.
            3002..=3006 => rev = 3,
            3007 => {
                rev = 3;
                more.push_str("rank: 'i', ");
                events.push(event(
                    of,
                    3,
                    "placed",
                    &placed(
                        "parent: 'uwb-3006', parent_rev: 3",
                        "parent: 'uwb-2', parent_rev: 2, rank: 'i'",
                    ),
                ));
            }
            3008 => {
                rev = 3;
                let to = "parent: 'uwb-2', parent_rev: 2, rank: 'i'";
                events.push(event(of, 3, "placed", &placed("parent: NONE", to)));
            }
            3009 => round = 2,
            3010 => version = 2,
            3011 => {
                rev = 3;
                let raised = "after: { decisions: [{ n: 1, answered: false }] }";
                events.push(event(of, 3, "decision_raised", raised));
            }
            _ => {}
        }
        if !more.contains("claim_epoch") {
            more.push_str("claim_epoch: 0u32, ");
        }
        let _ = write!(more, "procedure: {}", run(version));
        tasks.push(task("uwb", number, rev, &more));
        // 3012 has none.
        if number != 3012 {
            events.extend(history(number, round));
        }
    }
    for claim in 1..=CLAIMS {
        let of = ("uwb", BUSY);
        let held = format!("claim: {{ epoch: {claim}u32 }}");
        let claimed = format!("after: {{ status: 'in_progress', {held} }}");
        let released = format!("before: {{ {held} }}, after: {{ status: 'open' }}");
        events.push(event(of, 1 + 2 * claim, "claimed", &claimed));
        events.push(event(of, 2 + 2 * claim, "released", &released));
    }
    server
        .sql(
            "OPTION IMPORT; INSERT INTO project { id: 'uwb', name: 'uwb', next_number: 4000, \
             repos: [], created_at: time::now() }; \
             CREATE procedure:['uwb', 'pr', 1] SET project = project:uwb, name = 'pr', \
             version = 1, defined_by = 'mac:a', defined_at = time::now(), \
             definition = { name: 'pr', step: [{ name: 'build', kind: 'work' }] };",
        )
        .await
        .unwrap();
    insert(server, "INTO task", &tasks).await;
    insert(server, "INTO event", &events).await;
    let edge =
        |from: u32, to: u32| format!("{{ in: task:['uwb', {from}], out: task:['uwb', {to}] }}");
    insert(server, "RELATION INTO blocks", &[edge(1, 3003)]).await;
    let children = [edge(2, 3005), edge(2, 3007)];
    insert(server, "RELATION INTO parent_of", &children).await;
}

/// A session as root, as `restore-test` has, that reads no answer over `bytes`.
async fn session(server: &ScratchServer, bytes: usize) -> Sql {
    let endpoint = Endpoint::parse(&format!("http://{}", server.address())).unwrap();
    Sql::root(&endpoint, ROOT_USER, &server.root().password)
        .await
        .unwrap()
        .on(NAMESPACE, DATABASE)
        .answers_up_to(bytes)
}

/// Every check reads a database whose every table of tasks or events is longer than an answer, and
/// finds what is wrong past the first pages of it, and nothing else. The same with answers that
/// hold whole pages.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_longer_than_an_answer_is_checked_to_its_end() {
    let Some((server, _rig)) = migrated().await else {
        return;
    };
    craft(&server).await;
    let (tasks, events) = counts(&server).await;
    assert_eq!(tasks, u64::from(TASKS));
    let manifest = Manifest {
        schema_version: muster_store::schema::latest(),
        tasks,
        events,
    };
    let expected = [
        "task: a procedure run that doesn't read as one or whose definition is missing, or a live \
         one whose definition doesn't read or lacks its step, 1 record(s): task:['uwb', 3010]",
        "task: rev behind the newest event that gives it, as in a torn export, 1 record(s): \
         task:['uwb', 3001] (rev 1, newest event 2)",
        "task: rev ahead of the newest event that gives it, though never claimed, with no blocker \
         or parent and served by no task, as in a torn export, 1 record(s): \
         task:['uwb', 3002] (rev 3, newest event 2)",
        "task: status or claim_epoch other than its newest status event records, as in a torn \
         export, 1 record(s): task:['uwb', 3000] (closed, claim_epoch 0; its created event at \
         rev 1: open)",
        "task: parent or rank other than its newest placed event records, as in a torn export, \
         1 record(s): task:['uwb', 3008] (under nothing, no rank; its placed event at rev 3: \
         under task:['uwb', 2], rank i)",
        "task: no event, though every task keeps at least its newest, 1 record(s): \
         task:['uwb', 3012]",
        "task: step, round or ended other than its newest procedure event records, as in a torn \
         export, 1 record(s): task:['uwb', 3009] (build round 1, done; its procedure_started \
         event at rev 2: build round 2, done)",
        "task: decisions other than its newest decision event records, as in a torn export, \
         1 record(s): task:['uwb', 3011]",
    ];
    let small = session(&server, ANSWER).await;
    let all_ids = small.query("SELECT VALUE id FROM task").await;
    assert!(matches!(all_ids, Err(SqlError::TooLarge)), "{all_ids:?}");
    for sql in [small, session(&server, crate::admin::sql::MAX_ANSWER).await] {
        let report = verify(&sql, &manifest).await.unwrap();
        let found: Vec<String> = report.findings.iter().map(ToString::to_string).collect();
        assert_eq!(found, expected);
    }
}

/// A task that the count has and the pages don't is an error: a walk that misses one would
/// otherwise pass without having checked it.
#[tokio::test(flavor = "multi_thread")]
async fn a_walk_that_reads_another_number_of_tasks_than_were_counted_fails() {
    let Some((server, _rig)) = migrated().await else {
        return;
    };
    insert(&server, "INTO task", &[task("uwb", 1, 1, "")]).await;
    let sql = session(&server, ANSWER).await;
    assert_eq!(check_history(&sql, 1).await.unwrap().len(), 1, "no event");
    let error = check_history(&sql, 2).await.unwrap_err();
    assert!(
        matches!(
            error,
            VerifyError::Changed {
                counted: 2,
                read: 1
            }
        ),
        "{error}"
    );
}

/// A record longer than an answer is an error that names it, not the end of the table.
#[tokio::test(flavor = "multi_thread")]
async fn a_record_longer_than_an_answer_is_an_error_that_names_it() {
    let Some((server, _rig)) = migrated().await else {
        return;
    };
    let long = "i".repeat(2000);
    // Each comes after one that fits. The first task's events are read before the second task.
    let ranked = format!("rank: '{long}', ");
    let tasks = [task("uwb", 1, 1, ""), task("uwb", 2, 1, &ranked)];
    insert(&server, "INTO task", &tasks).await;
    let created = event(("uwb", 1), 1, "created", "after: { status: 'open' }");
    let after = format!("after: {{ status: '{long}' }}");
    let closed = event(("uwb", 1), 2, "closed", &after);
    let sql = session(&server, 1000).await;
    for (added, record) in [
        (created, "task:['uwb', 2]"),
        (closed, "event:['uwb', 1, 2]"),
    ] {
        insert(&server, "INTO event", &[added]).await;
        let error = check_history(&sql, 2).await.unwrap_err();
        assert_eq!(error.exit_code(), ExitCode::Internal);
        assert_eq!(
            format!("{:#}", anyhow::Error::new(error)),
            format!(
                "{record} is too long to check: SurrealDB answered with more than the 16 MiB an \
                 admin command reads"
            )
        );
    }
}

/// What the history check reads beside a page, it seeks through an index. Without that each page
/// would read the whole table.
#[tokio::test(flavor = "multi_thread")]
async fn a_pages_events_and_parents_are_sought_by_their_indexes() {
    let Some((server, _rig)) = migrated().await else {
        return;
    };
    let page = [1, 9].map(|number| json!({"id": format!("task:['uwb', {number}]")}));
    for (query, index) in sought(&page) {
        let plan = rows(&server, &format!("EXPLAIN {query}")).await.to_string();
        assert!(plan.contains(index), "{query}: {plan}");
    }
}

/// How large the measured database is: N4's 500,000 tasks, in 50 projects.
const PROJECTS: u32 = 50;
const EACH: u32 = 10_000;

/// One project of the measured database, from task `first` on: every task was claimed and closed
/// but one in five, which is blocked by the one before and was bumped with no event. All but 50
/// epics are under one, a fifth of them put there by a `placed` event, and a tenth had a run.
async fn seed(server: &ScratchServer, project: &str, first: u32) {
    let (mut tasks, mut events, mut blocks, mut parents) = (vec![], vec![], vec![], vec![]);
    let edge = |from: u32, to: u32| {
        format!("{{ in: task:['{project}', {from}], out: task:['{project}', {to}] }}")
    };
    for number in first..first + 500 {
        let of = (project, number);
        let mut more = format!("report: '{}', ", "a report of some length ".repeat(8));
        events.push(event(of, 1, "created", "after: { status: 'open' }"));
        let mut rev = 1;
        if number % 5 == 0 {
            blocks.push(edge(number - 1, number));
            more.push_str("claim_epoch: 0u32, ");
        } else {
            let claimed = "after: { status: 'in_progress', claim: { epoch: 1u32 } }";
            events.push(event(of, 2, "claimed", claimed));
            let closed = "before: { claim: { epoch: 1u32 } }, after: { status: 'closed' }";
            events.push(event(of, 3, "closed", closed));
            more.push_str("status: 'closed', outcome: 'done', claim_epoch: 1u32, ");
            rev = 3;
        }
        if number > 50 {
            let epic = 1 + number % 50;
            parents.push(edge(epic, number));
            if number % 5 == 1 {
                rev += 1;
                let to =
                    format!("after: {{ parent: '{project}-{epic}', parent_rev: 1, rank: 'i' }}");
                events.push(event(of, rev, "placed", &to));
                more.push_str("rank: 'i', ");
            }
        }
        if number % 10 == 2 {
            rev += 1;
            let ended = "after: { step: 'build', round: 1, ended: 'done' }";
            events.push(event(of, rev, "procedure_ended", ended));
            let _ = write!(more, "procedure: {}, ", run(1));
        }
        tasks.push(task(
            project,
            number,
            rev + u32::from(number % 5 == 0),
            &more,
        ));
    }
    insert(server, "INTO task", &tasks).await;
    insert(server, "INTO event", &events).await;
    insert(server, "RELATION INTO blocks", &blocks).await;
    insert(server, "RELATION INTO parent_of", &parents).await;
}

/// A line of `/proc/<pid>/status`, such as the most memory the process has held.
fn status(pid: &str, key: &str) -> String {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    let line = status.lines().find(|line| line.starts_with(key));
    line.unwrap_or(key).to_owned()
}

/// `verify` on a database of N4's size, as a restore runs it. A measurement, not a check: run it
/// by hand on Linux, in an optimised build, once.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement at N4's scale, run by hand"]
async fn measure_verify_at_n4s_scale() {
    let mut config = ScratchConfig::new(Storage::SurrealKv);
    config.provision = Provision::Muster;
    let Some(server) = ScratchServer::start_or_skip_with(&config).await else {
        return;
    };
    let rig = Rig::of(&server);
    rig.run(Admin::Migrate).await.ok();
    // Building these is most of the seeding, and nothing here reads them.
    let text = "REMOVE INDEX task_title ON task; REMOVE INDEX task_body ON task;";
    server.sql(text).await.unwrap();
    let begun = Instant::now();
    for project in 0..PROJECTS {
        let define = format!(
            "OPTION IMPORT; INSERT INTO project {{ id: 'lt{project:02}', name: 'load', \
             next_number: 20000, repos: [], created_at: time::now() }}; \
             CREATE procedure:['lt{project:02}', 'pr', 1] SET project = project:lt{project:02}, \
             name = 'pr', version = 1, defined_by = 'mac:a', defined_at = time::now(), \
             definition = {{ name: 'pr', step: [{{ name: 'build', kind: 'work' }}] }};"
        );
        server.sql(&define).await.unwrap();
    }
    let batches = (0..PROJECTS).flat_map(|project| (0..EACH / 500).map(move |n| (project, n)));
    stream::iter(batches.map(Ok::<_, std::convert::Infallible>))
        .try_for_each_concurrent(4, |(project, n)| {
            let server = &server;
            async move {
                seed(server, &format!("lt{project:02}"), 1 + 500 * n).await;
                Ok(())
            }
        })
        .await
        .unwrap();
    let (tasks, events) = counts(&server).await;
    eprintln!(
        "seeded {tasks} tasks, {events} events in {:?}",
        begun.elapsed()
    );
    let manifest = rig.manifest(tasks, events);
    let surreal = server.pid().unwrap().to_string();
    // The most memory held is counted again from here on.
    for pid in ["self", &surreal] {
        let _ = std::fs::write(format!("/proc/{pid}/clear_refs"), "5");
        eprintln!("{pid} before: {}", status(pid, "VmRSS"));
    }
    let begun = Instant::now();
    let out = rig.run(Admin::Verify { manifest }).await.ok();
    eprintln!("{out}took {:?}", begun.elapsed());
    for pid in ["self", &surreal] {
        eprintln!("{pid} at most: {}", status(pid, "VmHWM"));
    }
}
