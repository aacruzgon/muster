//! `verify` on a database the store wrote, which passes, and on one with bad records that an
//! import lets in, each of which it names (docs/backup-and-recovery.md, "Restore", step 6).

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    Adopt, AgentKind, BlockedOn, Credential, Destination, ExitCode, HealthChange, HealthLevel,
    Lease, Link, LinkKind, NewNotice, NoteKind, NoticeKind, Outcome, PlanReason, ProjectKey,
    PushTarget, RepoMatch, RoadmapChange, RoadmapRequest, RootEpic, Subscription, TaskId, TaskKind,
    Title,
};
use muster_store::{
    AgentReport, BlockRequest, ClaimRequest, ClaimTarget, CloseRequest, NewTask, ProcedureStart,
    RoadmapWrite, StepOutcome, StepRequest, Store, SurrealStore,
};
use muster_testkit::procedure::largest_run;
use muster_testkit::surreal::ScratchServer;
use serde_json::json;

use super::{
    Rig, agent, answered, by, chain, claim, fresh, migrated, new_task, project, rows, store, task,
};
use crate::admin::error::AdminError;
use crate::admin::socket::{self as admin_socket, Probe, SocketError};
use crate::admin::surreal_cli::{self, Login};
use crate::admin::verify::{LARGEST_RUN, RUN_PAGE as PAGE, VerifyError, status_verbs};
use crate::admin::{Admin, execute, sql::Endpoint};

/// Writes through the store at least one of everything the schema holds: every table, every
/// edge kind, every optional field both set and absent.
pub(super) async fn everything(store: &SurrealStore) {
    let uwb = projects(store).await;
    let tasks = tasks_in_every_state(store, &uwb).await;
    edges(store, &tasks).await;
    subscriptions_and_agents(store, &uwb).await;
    notices(store, &tasks.child).await;
}

/// A change of `uwb`'s plan that must be made, and the root it named.
async fn plan(store: &SurrealStore, change: RoadmapChange) -> Option<TaskId> {
    let write = RoadmapWrite {
        project: "uwb".parse().unwrap(),
        request: RoadmapRequest {
            reason: PlanReason::new("a plan").unwrap(),
            changes: vec![change],
        },
        dry_run: false,
        launcher: None,
    };
    let orch = by("mac:orch");
    let made = store.change_roadmap(&orch, &write, &answered).await;
    fresh(made.unwrap()).decision.root.map(|root| root.epic.id)
}

/// A roadmap of `uwb`, whose new root has a task under it, with a rank there. Gives the root.
pub(super) async fn roadmap(store: &SurrealStore) -> TaskId {
    let root = RoadmapChange::Root {
        epic: RootEpic::New(Title::new("The plan").unwrap()),
        adopt: Adopt::These(Vec::new()),
    };
    let root = plan(store, root).await.unwrap();
    let planned = task(store, new_task(&"uwb".parse().unwrap(), "planned")).await;
    let place = RoadmapChange::Place {
        task: planned,
        to: Destination::Under(root.clone()),
    };
    let _ = plan(store, place).await;
    root
}

/// A notice about a task and a `health` notice, one read, and a push target (R4).
async fn notices(store: &SurrealStore, task: &TaskId) {
    let at = Timestamp::now();
    let orch = agent("mac:orch");
    let report = AgentReport {
        agent: &orch,
        kind: AgentKind::Human,
        model: None,
        launcher: None,
        run: None,
        orchestrator: None,
    };
    store.touch_agent(report, at).await.unwrap();
    let written = store
        .write_notices(vec![
            NewNotice {
                agent: agent("mac:orch"),
                kind: NoticeKind::Ready,
                task: Some(task.clone()),
                event: None,
                source: "rev:1".into(),
                created_at: at,
                detail: None,
                health: None,
            },
            NewNotice {
                agent: agent("mac:orch"),
                kind: NoticeKind::Health,
                task: None,
                event: None,
                source: "notifier_lag@t".into(),
                created_at: at,
                detail: None,
                health: Some(HealthChange {
                    check: "notifier_lag".into(),
                    level: HealthLevel::Warn,
                    was: HealthLevel::Ok,
                    detail: "p95 22 s".into(),
                }),
            },
        ])
        .await
        .unwrap();
    fresh(
        store
            .mark_inbox_read(&by("mac:orch"), written[0].number, &answered)
            .await
            .unwrap(),
    );
    fresh(
        store
            .set_push(&by("mac:orch"), Some(PushTarget::Rex), &answered)
            .await
            .unwrap(),
    );
}

/// Two projects, the first mapped by a remote and by a path.
async fn projects(store: &SurrealStore) -> [ProjectKey; 2] {
    let keys = [project(store, "uwb").await, project(store, "other").await];
    let maps = [
        RepoMatch::Remote {
            url: "git@github.com:org/repo.git".parse().unwrap(),
        },
        RepoMatch::Path {
            machine: "mac".parse().unwrap(),
            path: "/Users/me/uwb".to_owned(),
        },
    ];
    for map in maps {
        fresh(
            store
                .map_repo(&by("mac:orch"), &keys[0], map, &answered)
                .await
                .unwrap(),
        );
    }
    keys
}

/// The tasks the edges join.
struct Joined {
    /// Held, and related to `child`.
    held: TaskId,
    /// A child that blocks its parent, deferred.
    child: TaskId,
    /// Blocked, and the task `closed` duplicates.
    blocked: TaskId,
    /// To be closed as a duplicate.
    closed: TaskId,
}

/// Tasks that are a parent and a child, claimed with a note, released and blocked.
async fn tasks_in_every_state(store: &SurrealStore, [uwb, other]: &[ProjectKey; 2]) -> Joined {
    let epic = task(store, new_task(uwb, "an epic")).await;
    let mut child = new_task(uwb, "a child that blocks");
    child.parent = Some(epic.clone());
    child.blocks = vec![epic];
    let child = task(store, child).await;
    let held = task(store, new_task(uwb, "held")).await;
    claim(store, "mac:w1", &held).await;
    fresh(
        store
            .add_note(
                &by("mac:w1"),
                &held,
                NoteKind::Finding,
                "found".to_owned(),
                None,
                &answered,
            )
            .await
            .unwrap(),
    );
    release(store, &task(store, new_task(uwb, "released")).await).await;
    let blocked = task(store, new_task(other, "blocked")).await;
    let request = BlockRequest {
        task: blocked.clone(),
        credential: Credential::NoToken,
        on: BlockedOn::Person,
        reason: "a question".to_owned(),
    };
    fresh(
        store
            .block(&by("mac:orch"), request, &answered)
            .await
            .unwrap(),
    );
    let closed = task(store, new_task(other, "closed")).await;
    Joined {
        held,
        child,
        blocked,
        closed,
    }
}

/// Claims `id` and gives it back, leaving a `last_claim`.
async fn release(store: &SurrealStore, id: &TaskId) {
    let request = ClaimRequest {
        target: ClaimTarget::Task(id.clone()),
        lease: Lease::new(SignedDuration::from_mins(5)).unwrap(),
    };
    let granted = fresh(
        store
            .claim(&by("mac:w2"), request, &answered)
            .await
            .unwrap(),
    );
    fresh(
        store
            .release(&by("mac:w2"), id, &granted.token, None, &answered)
            .await
            .unwrap(),
    );
}

/// The edge kinds `create_task` didn't make, a close with a report, and a deferral.
async fn edges(store: &SurrealStore, tasks: &Joined) {
    for (kind, from, to) in [
        (LinkKind::Duplicates, &tasks.closed, &tasks.blocked),
        (LinkKind::RelatesTo, &tasks.child, &tasks.held),
    ] {
        let link = Link::new(kind, from.clone(), to.clone()).unwrap();
        fresh(store.link(&by("mac:orch"), link, &answered).await.unwrap());
    }
    let request = CloseRequest {
        task: tasks.closed.clone(),
        credential: Credential::NoToken,
        outcome: Outcome::Duplicate,
        duplicate_of: None,
        report: Some("the same as the other".to_owned()),
    };
    fresh(
        store
            .close(&by("mac:orch"), request, &answered)
            .await
            .unwrap(),
    );
    let until = Timestamp::now() + SignedDuration::from_hours(24);
    fresh(
        store
            .defer(&by("mac:orch"), &tasks.child, Some(until), &answered)
            .await
            .unwrap(),
    );
}

/// A subscription to one project and one to all, and an agent seen, then retired.
async fn subscriptions_and_agents(store: &SurrealStore, [uwb, _]: &[ProjectKey; 2]) {
    for (project, expires_at) in [
        (Some(uwb.clone()), None),
        (None, Some(Timestamp::now() + SignedDuration::from_hours(1))),
    ] {
        let subscription = Subscription {
            agent: agent("mac:orch"),
            project,
            notices: [NoticeKind::Ready, NoticeKind::Closed].into(),
            expires_at,
        };
        fresh(
            store
                .subscribe(&by("mac:orch"), subscription, &answered)
                .await
                .unwrap(),
        );
    }
    let worker = agent("mac:w1");
    let report = AgentReport {
        agent: &worker,
        kind: AgentKind::Claude,
        model: Some("opus"),
        launcher: None,
        run: None,
        orchestrator: None,
    };
    store.touch_agent(report, Timestamp::now()).await.unwrap();
    store
        .retire_agents(Timestamp::now() + SignedDuration::from_secs(1))
        .await
        .unwrap();
    // A machine sample with every optional figure and a GPU, so each field is checked.
    let reading = muster_core::MachineReading {
        cpus: 16,
        load: 2.5,
        cpu_pressure: Some(1.5),
        memory_total_mib: 64_000,
        memory_available_mib: 20_000,
        memory_pressure: Some(0.25),
        memory_level: Some(muster_core::MemoryLevel::Normal),
        swap_total_mib: 8_192,
        swap_used_mib: 100,
        disk_total_mib: 1_900_000,
        disk_free_mib: 700_000,
        gpus: vec![muster_core::GpuReading {
            busy_percent: 87,
            memory_used_mib: 6_000,
            memory_total_mib: 8_192,
        }],
    };
    fresh(
        store
            .record_machine_sample(&by("debian:muster-host"), reading, &answered)
            .await
            .unwrap(),
    );
}

/// How many tasks and events the database holds.
pub(super) async fn counts(server: &ScratchServer) -> (u64, u64) {
    let count = |table: &'static str| async move {
        rows(
            server,
            &format!("SELECT count() AS n FROM {table} GROUP ALL"),
        )
        .await[0]["n"]
            .as_u64()
            .unwrap_or(0)
    };
    (count("task").await, count("event").await)
}

fn verify(manifest: &Path) -> Admin {
    Admin::Verify {
        manifest: manifest.to_owned(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_the_store_wrote_passes() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    everything(&store(&rig, &server).await).await;
    // Every live table has a row, except the uncommitted archive marker. A fresh database
    // also has no migrated legacy prefix; only an upgrade populates that table. This fixture defines no procedures.
    let info = rows(&server, "INFO FOR DB").await;
    for table in info["tables"].as_object().unwrap().keys() {
        if matches!(
            table.as_str(),
            "event_archive" | "background_legacy" | "procedure"
        ) {
            continue;
        }
        let found = rows(&server, &format!("SELECT * FROM {table} LIMIT 1")).await;
        assert_eq!(found.as_array().unwrap().len(), 1, "{table} is empty");
    }
    let (tasks, events) = counts(&server).await;
    assert!(tasks >= 6 && events > tasks, "{tasks} {events}");
    let out = rig.run(verify(&rig.manifest(tasks, events))).await.ok();
    assert_eq!(
        out,
        format!("verify passed: {tasks} tasks, {events} events\n")
    );
}

/// A server holds the lock before it listens and while it stops, and keeps it in the runtime
/// directory it was started with, which may be another than `verify`'s.
#[tokio::test(flavor = "multi_thread")]
async fn it_refuses_while_a_server_holds_the_admin_lock() {
    let Some((_server, mut rig)) = migrated().await else {
        return;
    };
    let manifest = rig.manifest(0, 0);
    let held = rig.hold_socket_lock();
    let path = rig.socket();
    for swapped in [false, true] {
        if swapped {
            let other = rig.env.other_runtime_dirs.remove(0);
            let own = rig.env.runtime_dir.replace(other);
            rig.env.other_runtime_dirs.extend(own);
        }
        let ran = rig.run(verify(&manifest)).await;
        assert_eq!(
            ran.out, "",
            "it says something of a database it didn't check"
        );
        let error = ran.err();
        assert!(
            matches!(&error, AdminError::Socket(SocketError::LockHeld(at)) if *at == path),
            "{error}"
        );
        assert_eq!(error.exit_code(), ExitCode::BadInput);
        assert!(chain(error).contains("stop `musterd` first"));
    }
    held.unlock().unwrap();
    rig.run(verify(&manifest)).await.ok();
}

/// An output that looks at the admin lock each time it is written to.
struct Watch {
    socket: PathBuf,
    seen: Vec<Probe>,
}

impl Write for Watch {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.seen.push(admin_socket::probe(&self.socket).unwrap());
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What it prints comes after its last read, so the lock was held through them all.
#[tokio::test(flavor = "multi_thread")]
async fn it_holds_the_admin_lock_until_it_says_what_it_found() {
    let Some((_server, rig)) = migrated().await else {
        return;
    };
    let command = verify(&rig.manifest(0, 0));
    let mut out = Watch {
        socket: rig.socket(),
        seen: Vec::new(),
    };
    execute(&command, &rig.config, &rig.env, &mut out, &mut Vec::new())
        .await
        .unwrap();
    out.seen.dedup();
    assert_eq!(out.seen, [Probe::Running]);
    assert_eq!(admin_socket::probe(&out.socket).unwrap(), Probe::Stopped);
}

#[tokio::test(flavor = "multi_thread")]
async fn committed_archive_records_fail_verify_and_restore_test() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let manifest = rig.manifest(0, 0);
    assert_eq!(
        rig.run(verify(&manifest)).await.ok(),
        "verify passed: 0 tasks, 0 events\n"
    );

    // Verify requires the whole table to be empty, including IDs other than `run`.
    server
        .sql("CREATE event_archive:other SET cutoff = time::now() - 400d")
        .await
        .unwrap();
    let ran = rig.run(verify(&manifest)).await;
    assert_eq!(
        ran.out,
        "verify: event_archive: committed archive records may have left the append-only guard open, \
         1 record(s): event_archive:other (see docs/backup-and-recovery.md, \"Event retention\")\n"
    );
    assert!(matches!(
        ran.err(),
        AdminError::ChecksFailed { findings: 1 }
    ));

    server
        .sql("CREATE event_archive:run SET cutoff = time::now() - 400d")
        .await
        .unwrap();
    let export = rig.dir.path().join("archive-marker.surql");
    let backup = server.muster_backup().unwrap();
    surreal_cli::export(
        &surreal_cli::binary(&rig.env),
        &Endpoint::parse(&rig.loaded().database_url).unwrap(),
        Login::Database {
            user: &backup.username,
            password: &backup.password,
        },
        &export,
    )
    .await
    .unwrap();
    let ran = rig
        .run(Admin::RestoreTest {
            file: export,
            manifest,
        })
        .await;
    assert_eq!(
        ran.out,
        "verify: event_archive: committed archive records may have left the append-only guard open, \
         2 record(s): event_archive:other, event_archive:run \
         (see docs/backup-and-recovery.md, \"Event retention\")\n"
    );
    let error = ran.err();
    assert!(matches!(error, AdminError::ChecksFailed { findings: 1 }));
    assert_eq!(error.exit_code(), ExitCode::Internal);
}

#[tokio::test(flavor = "multi_thread")]
async fn counts_that_differ_from_the_manifest_fail() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    everything(&store(&rig, &server).await).await;
    let (tasks, events) = counts(&server).await;
    for (manifest, line) in [
        (
            rig.manifest(tasks + 1, events),
            format!(
                "verify: task: the manifest counts {}, the database holds {tasks}\n",
                tasks + 1
            ),
        ),
        (
            rig.manifest(tasks, events - 1),
            format!(
                "verify: event: the manifest counts {}, the database holds {events}\n",
                events - 1
            ),
        ),
    ] {
        let ran = rig.run(verify(&manifest)).await;
        assert_eq!(ran.out, line);
        let error = ran.err();
        assert!(
            matches!(error, AdminError::ChecksFailed { findings: 1 }),
            "{error}"
        );
        assert_eq!(error.exit_code(), ExitCode::Internal);
    }
}

/// A task row as SurrealQL, with `changes` taking the place of its valid values; an empty
/// value leaves the field out.
fn task_row(number: u32, changes: &[(&str, &str)]) -> String {
    let time = "d'2026-11-25T10:00:00Z'";
    let id = format!("task:['uwb', {number}]");
    let mut fields: Vec<(&str, &str)> = vec![
        ("id", &id),
        ("project", "project:uwb"),
        ("title", "'crafted'"),
        ("body", "''"),
        ("kind", "'task'"),
        ("priority", "2u8"),
        ("status", "'open'"),
        ("labels", "{,}"),
        ("acceptance", "[]"),
        ("files", "[]"),
        ("claim_epoch", "0u32"),
        ("rev", "1u32"),
        ("created_at", time),
        ("updated_at", time),
    ];
    for (name, value) in changes {
        match fields.iter_mut().find(|(field, _)| field == name) {
            Some(field) => field.1 = value,
            None => fields.push((name, value)),
        }
    }
    let body: Vec<String> = fields
        .iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(name, value)| format!("{name}: {value}"))
        .collect();
    format!("INSERT [ {{ {} }} ];", body.join(", "))
}

/// A claim object, with `changes` taking the place of its valid values.
fn claim_object(changes: &[(&str, &str)]) -> String {
    let token = format!("'{}'", "c".repeat(64));
    let mut fields: Vec<(&str, &str)> = vec![
        ("agent", "'mac:w9'"),
        ("token", &token),
        ("epoch", "1u32"),
        ("claimed_at", "d'2026-11-25T10:00:00Z'"),
        ("lease_until", "d'2026-11-25T11:00:00Z'"),
    ];
    for (name, value) in changes {
        let field = fields.iter_mut().find(|(field, _)| field == name).unwrap();
        field.1 = value;
    }
    let body: Vec<String> = fields
        .iter()
        .map(|(name, value)| format!("{name}: {value}"))
        .collect();
    format!("{{ {} }}", body.join(", "))
}

/// A crafted record and the one check it is made to fail.
struct Bad {
    /// The statement that inserts it.
    statement: String,
    /// Its table.
    table: &'static str,
    /// The field that doesn't fit; `None` for the edge check and the claim check.
    field: Option<&'static str>,
    /// Its record id.
    id: String,
}

/// Tasks each with one thing wrong.
fn bad_tasks() -> Vec<Bad> {
    let short = claim_object(&[("token", "'ab'")]);
    let epoch = claim_object(&[("epoch", "'1'")]);
    let ended = format!(
        "{{ agent: 'mac:w9', token: '{}', epoch: 1u32, ended: 'lost' }}",
        "d".repeat(64)
    );
    let changes: [(&str, &str, &str); 21] = [
        ("priority", "priority", "5u8"),
        ("status", "status", "'done'"),
        ("kind", "kind", "'story'"),
        ("title", "title", ""),
        ("title", "title", "7"),
        ("title", "title", "''"),
        ("body", "body", ""),
        ("labels", "labels", "['a', 'a']"),
        ("files.*", "files", "[1]"),
        ("rev", "rev", "-1"),
        ("claim_epoch", "claim_epoch", "4294967296"),
        ("created_at", "created_at", "'2026-11-25'"),
        ("project", "project", "task:['uwb', 1]"),
        ("defer_until", "defer_until", "NULL"),
        ("outcome", "outcome", "'fixed'"),
        ("claim.token", "claim", &short),
        ("claim.epoch", "claim", &epoch),
        ("claim", "claim", "'mac:w9'"),
        ("last_claim.ended", "last_claim", &ended),
        ("blocked.since", "blocked", "{ reason: 'r', on: 'person' }"),
        (
            "blocked.on",
            "blocked",
            "{ reason: 'r', on: 'someone', since: d'2026-11-25T10:00:00Z' }",
        ),
    ];
    let mut bad: Vec<Bad> = (101..)
        .zip(changes)
        .map(|(number, (field, changed, value))| Bad {
            statement: task_row(number, &[(changed, value)]),
            table: "task",
            field: Some(field),
            id: format!("task:['uwb', {number}]"),
        })
        .collect();
    // In progress without a claim is its own check.
    bad.push(Bad {
        statement: task_row(130, &[("status", "'in_progress'")]),
        table: "task",
        field: None,
        id: "task:['uwb', 130]".to_owned(),
    });
    bad
}

/// Edges that don't join two existing tasks.
fn bad_edges() -> Vec<Bad> {
    [
        ("blocks", "dangling", "task:['uwb', 1]", "task:['uwb', 999]"),
        (
            "parent_of",
            "orphan",
            "task:['uwb', 999]",
            "task:['uwb', 3]",
        ),
    ]
    .into_iter()
    .map(|(table, id, from, to)| Bad {
        statement: format!("INSERT RELATION [ {{ id: {table}:{id}, in: {from}, out: {to} }} ];"),
        table,
        field: None,
        id: format!("{table}:{id}"),
    })
    .collect()
}

/// A bad row in each of the other tables that hold values.
fn bad_rows() -> Vec<Bad> {
    let time = "d'2026-11-25T10:00:00Z'";
    let token = "e".repeat(64);
    [
        (
            "note",
            "body",
            "note:nobody",
            format!(
                "task: task:['uwb', 1], author: 'mac:a', kind: 'progress', \
                 created_at: {time}, task_rev: 90u32, task_seq: 0u16"
            ),
        ),
        (
            "event",
            "task_seq",
            "event:seq",
            format!(
                "task: task:['uwb', 1], task_rev: 91u32, task_seq: 70000, actor: 'mac:a', \
                 machine: 'mac', verb: 'edited', at: {time}"
            ),
        ),
        (
            "event",
            "verb",
            "event:verb",
            format!("actor: 'mac:a', machine: 'mac', verb: 'removed', at: {time}"),
        ),
        (
            "project",
            "repos.*.by",
            "project:bad",
            format!("name: 'bad', next_number: 1, repos: [{{ by: 'url' }}], created_at: {time}"),
        ),
        (
            "subscription",
            "notices.*",
            "subscription:bad",
            "agent: 'mac:a', notices: {'ready', 'opened'}".to_owned(),
        ),
        (
            "request",
            "hash",
            "request:short",
            format!(
                "hash: 'abc', response: {{ status: 200, content_type: 'a', body: b\"00\" }}, \
                 created_at: {time}"
            ),
        ),
        (
            "request",
            "response.body",
            "request:text",
            format!(
                "hash: '{token}', response: {{ status: 200, content_type: 'a', body: 'text' }}, \
                 created_at: {time}"
            ),
        ),
        (
            "agent",
            "kind",
            "agent:odd",
            format!("kind: 'robot', first_seen: {time}, last_seen: {time}, inbox_read: 0"),
        ),
        ("counter", "n", "counter:odd", "n: 'many'".to_owned()),
    ]
    .into_iter()
    .map(|(table, field, id, rest)| Bad {
        statement: format!("INSERT [ {{ id: {id}, {rest} }} ];"),
        table,
        field: Some(field),
        id: id.to_owned(),
    })
    .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn every_bad_record_an_import_lets_in_is_named_by_the_check_it_fails() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    everything(&store(&rig, &server).await).await;
    let (tasks, events) = counts(&server).await;
    let bad: Vec<Bad> = [bad_tasks(), bad_edges(), bad_rows()]
        .into_iter()
        .flatten()
        .collect();
    let file = rig.dir.path().join("bad.surql");
    let statements: Vec<&str> = bad.iter().map(|b| b.statement.as_str()).collect();
    std::fs::write(
        &file,
        format!("OPTION IMPORT;\n{}\n", statements.join("\n")),
    )
    .unwrap();
    // The import takes every one of them: the schema's checks don't run.
    surreal_cli::import(
        &surreal_cli::binary(&rig.env),
        &Endpoint::parse(&rig.loaded().database_url).unwrap(),
        Login::Root {
            password: &server.root().password,
        },
        &file,
    )
    .await
    .unwrap();

    let added = |table: &str| u64::try_from(bad.iter().filter(|b| b.table == table).count());
    let (added, added_events) = (added("task").unwrap(), added("event").unwrap());
    let ran = rig
        .run(verify(&rig.manifest(tasks + added, events + added_events)))
        .await;
    let lines: Vec<&str> = ran.out.lines().collect();
    // Each check that has a bad record is one finding, which counts and names its records;
    // nothing else is reported.
    let mut expected = std::collections::BTreeMap::<String, Vec<&str>>::new();
    for Bad {
        table, field, id, ..
    } in &bad
    {
        let check = match field {
            Some(field) => format!("verify: {table}.{field} doesn't fit "),
            None if *table == "task" => "verify: task: in_progress with no claim, ".to_owned(),
            None => format!("verify: {table}: edges that don't join two existing tasks, "),
        };
        expected.entry(check).or_default().push(id);
    }
    // A field's type covers its elements', so these two records fail the field above too.
    for (check, id) in [
        ("task.files", "task:['uwb', 109]"),
        ("subscription.notices", "subscription:bad"),
    ] {
        let check = format!("verify: {check} doesn't fit ");
        assert!(expected.insert(check, vec![id]).is_none());
    }
    // No crafted task has an event, and `event:seq` is far ahead of the task it names.
    let crafted = bad.iter().filter(|b| b.table == "task");
    expected.insert(
        "verify: task: no event, ".to_owned(),
        crafted.map(|b| b.id.as_str()).collect(),
    );
    expected.insert(
        "verify: task: rev behind the newest event that gives it, ".to_owned(),
        vec!["task:['uwb', 1]"],
    );
    for (check, ids) in &expected {
        let found: Vec<&&str> = lines.iter().filter(|l| l.starts_with(check)).collect();
        let [line] = found.as_slice() else {
            panic!("{check}: {found:?}\n{}", ran.out);
        };
        assert!(
            line.contains(&format!("{} record(s): ", ids.len())),
            "{line}"
        );
        for id in ids.iter().take(5) {
            assert!(line.contains(id), "{line} lacks {id}");
        }
    }
    assert_eq!(lines.len(), expected.len(), "{}", ran.out);
    let error = ran.err();
    assert!(
        matches!(error, AdminError::ChecksFailed { findings } if findings == expected.len()),
        "{error}"
    );
    assert_eq!(error.exit_code(), ExitCode::Internal);
}

/// `ready` and a claim pass over a task whose run the store can't read, so `verify` names it:
/// a run that doesn't decode, and a live one whose definition or step isn't there. So is an ended
/// run of a definition that is gone, which was lost, though the store reads it. A sound run and
/// a task with none are no finding.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_the_store_cant_read_is_a_finding() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let run = |number: u32, change: &str| {
        let run = format!(
            "object::extend({{ name: 'pr', version: 1, step: 'build', \
             since: '2026-11-24T12:00:00Z', round: 1, rounds: {{ build: 1 }}, heads: [], \
             start: {{ issue: 541 }}, evidence: {{}}, authors: ['mac:a'], breaches: 0, \
             report: 'built' }}, {change})"
        );
        task_row(number, &[("procedure", &run)])
    };
    let sound = [
        run(201, "{}"),
        run(202, "{ ended: 'detached' }"),
        task_row(203, &[]),
        // The store reads these as no report and as text.
        run(204, "{ report: NULL }"),
        run(205, "{ report: d'2026-11-24T12:00:00Z' }"),
        run(206, "{ report: NULL, ended: 'done' }"),
    ];
    let bad = [
        "{ version: 9 }",
        "{ step: 'audit' }",
        "{ report: 5 }",
        "{ evidence: 'none' }",
        "{ start: { n: [1] } }",
        "{ authors: ['nobody'] }",
        "{ since: 'today' }",
        "{ name: NONE, version: NONE }",
        "{ name: { a: 1 }, version: [NULL] }",
        // It decodes as a live run, and the store selects no steps for it.
        "{ ended: NULL }",
        "{ report: { a: 1 } }",
    ];
    let mut bad: Vec<String> = (211..).zip(bad).map(|(n, change)| run(n, change)).collect();
    // As a damaged import leaves it: the check must go on past a project that is no record.
    bad.push(run(222, "{}").replace("project: project:uwb", "project: 'uwb'"));
    bad.push(run(223, "{ version: 9, ended: 'detached' }"));
    let time = "d'2026-11-25T10:00:00Z'";
    server
        .sql(&format!(
            "OPTION IMPORT; INSERT INTO project {{ id: 'uwb', name: 'uwb', next_number: 300, repos: [], \
             created_at: {time} }}; \
             CREATE procedure:['uwb', 'pr', 1] SET project = project:uwb, name = 'pr', \
             version = 1, defined_by = 'mac:a', defined_at = {time}, \
             definition = {{ step: [{{ name: 'build', kind: 'work' }}] }}; {}{}",
            sound.concat(),
            bad.concat()
        ))
        .await
        .unwrap();
    // The store agrees on each: it claims the sound ones and none of the others.
    let store = store(&rig, &server).await;
    let reads = async |number: u32| {
        let request = ClaimRequest {
            target: ClaimTarget::Task(format!("uwb-{number}").parse().unwrap()),
            lease: Lease::new(Lease::MAX).unwrap(),
        };
        let claimed = store.claim(&by("mac:a"), request, &answered).await;
        claimed.is_ok()
    };
    for number in (201..207).chain(211..223) {
        assert_eq!(reads(number).await, number < 211, "uwb-{number}");
    }
    assert!(
        reads(223).await,
        "the store reads no definition of an ended run"
    );
    let line = run_finding(&rig, &server).await;
    let ids = (211..216).map(|n| format!("task:['uwb', {n}]"));
    let ids = ids.collect::<Vec<_>>().join(", ");
    assert!(
        line.ends_with(&format!(" 13 record(s): {ids}, ...")),
        "{line}"
    );
}

/// The two rules of a roadmap that no field's definition holds: whatever way a root or a rank
/// breaks one, `verify` names the project or the task.
#[tokio::test(flavor = "multi_thread")]
async fn a_root_or_a_rank_that_breaks_a_rule_is_a_finding() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let store = store(&rig, &server).await;
    everything(&store).await;
    let top = roadmap(&store).await;
    let project = "uwb".parse().unwrap();
    let other = task(&store, new_task(&"other".parse().unwrap(), "elsewhere")).await;
    let plain = task(&store, new_task(&project, "no epic")).await;
    let loose = task(&store, new_task(&project, "loose")).await;
    let record = |id: &TaskId| format!("task:['{}', {}]", id.project, id.number);
    let (tasks, events) = counts(&server).await;
    let manifest = rig.manifest(tasks, events);
    let (over, root) = (record(&plain), record(&top));
    let elsewhere = format!("UPDATE {} SET kind = 'epic'", record(&other));
    for (damage, repair, told) in [
        (
            format!("UPDATE project:uwb SET roadmap = {over}"),
            format!("UPDATE project:uwb SET roadmap = {root}"),
            &["project: a roadmap whose root"][..],
        ),
        (
            "UPDATE project:uwb SET roadmap = task:['uwb', 9999]".to_owned(),
            format!("UPDATE project:uwb SET roadmap = {root}"),
            &["project: a roadmap whose root"][..],
        ),
        (
            format!(
                "{elsewhere}; UPDATE project:uwb SET roadmap = {}",
                record(&other)
            ),
            format!("UPDATE project:uwb SET roadmap = {root}"),
            &["project: a roadmap whose root"][..],
        ),
        (
            format!("RELATE {over}->parent_of->{root}"),
            format!("DELETE {root}<-parent_of"),
            // The event that named the root says that it is under nothing.
            &[
                "task: parent or rank other than its newest placed event records",
                "project: a roadmap whose root",
            ],
        ),
        (
            format!("UPDATE {} SET rank = 'i'", record(&loose)),
            format!("UPDATE {} SET rank = NONE", record(&loose)),
            &["task: a rank with no parent"],
        ),
    ] {
        server.sql(&format!("{damage};")).await.unwrap();
        let ran = rig.run(verify(&manifest)).await;
        let out = ran.out.clone();
        let error = ran.err();
        assert!(
            matches!(error, AdminError::ChecksFailed { findings } if findings == told.len()),
            "{damage}: {out}"
        );
        for (line, told) in out.lines().zip(told) {
            assert!(
                line.starts_with(&format!("verify: {told}")),
                "{damage}: {out}"
            );
        }
        server.sql(&format!("{repair};")).await.unwrap();
        rig.run(verify(&manifest)).await.ok();
    }
}

/// A claim, a close and a reopen of the task a run's step spawned each bump the run's task and
/// record nothing about it (docs/concurrency.md, "Write skew"). So that task is ahead of its
/// events with nothing torn, even if nobody ever claimed it and nothing blocks it: here its
/// `work` step was passed by force.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_the_store_wrote_passes_though_its_audit_bumped_its_task() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let store = store(&rig, &server).await;
    let uwb = project(&store, "uwb").await;
    let definition = serde_json::from_value(json!({"name": "pr", "step": [
        {"name": "build", "kind": "work", "next": "audit"},
        {"name": "audit", "kind": "task", "task": {"title": "Audit {title}", "body": ""}}
    ]}))
    .unwrap();
    fresh(
        store
            .define_procedure(&by("mac:orch"), &uwb, &definition, &answered)
            .await
            .unwrap(),
    );
    let start = ProcedureStart {
        name: "pr".to_owned(),
        evidence: muster_core::Evidence::new(),
    };
    let run = new_task(&uwb, "never claimed");
    let run = fresh(
        store
            .create_task_with_run(&by("mac:orch"), run, &start, &answered)
            .await
            .unwrap(),
    );
    let forced = StepRequest {
        task: run.id.clone(),
        step: "build".to_owned(),
        outcome: StepOutcome::Pass,
        evidence: muster_core::Evidence::new(),
        report: Some("by hand".to_owned()),
        reason: None,
        credential: Credential::Force,
        launcher: None,
        lease: Lease::new(Lease::MIN).unwrap(),
    };
    let run = fresh(
        store
            .report_step(&by("mac:orch"), forced, &answered)
            .await
            .unwrap(),
    );
    let audit = run.procedure.as_deref().unwrap().awaits.clone().unwrap();
    claim(&store, "mac:auditor", &audit).await;
    assert!(store.task(&run.id).await.unwrap().rev > run.rev, "bumped");
    let (tasks, events) = counts(&server).await;
    let out = rig.run(verify(&rig.manifest(tasks, events))).await.ok();
    assert!(out.starts_with("verify passed: "), "{out}");
}

/// The one line `verify` prints about runs the store can't read.
async fn run_finding(rig: &Rig, server: &ScratchServer) -> String {
    let (tasks, events) = counts(server).await;
    let ran = rig.run(verify(&rig.manifest(tasks, events))).await;
    let out = ran.out.clone();
    let error = chain(ran.err());
    let found: Vec<&str> = out
        .lines()
        .filter(|line| line.contains("a procedure run"))
        .collect();
    let [line] = found.as_slice() else {
        panic!("{out}{error}");
    };
    (*line).to_owned()
}

/// The store decodes every step of a live run's definition, its `kind` and its spawned task's
/// `exclude` with its name, so one it can't read is a finding for each live run of that
/// definition, whichever step the run is at. An ended run's only has to be there. (The
/// re-audit of `4dd7fd1c` in PR #595: only the names were checked.)
#[tokio::test(flavor = "multi_thread")]
async fn a_definition_whose_steps_the_store_cant_read_is_a_finding() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let build = "{ name: 'build', kind: 'work' }";
    let steps = [
        // Read.
        format!("[{build}, {{ name: 'audit', kind: 'task', task: {{ exclude: 'authors' }} }}]"),
        format!("[{build}, {{ name: 'audit', kind: 'task', task: {{ title: 'A' }} }}]"),
        // Not read.
        "[{ name: 'build', kind: 'later' }]".to_owned(),
        "[{ name: 'build' }]".to_owned(),
        format!("[{build}, {{ name: 'audit', kind: 'later' }}]"),
        format!("[{build}, {{ name: 'audit', kind: 'task', task: {{ exclude: 'nobody' }} }}]"),
        format!("[{build}, {{ kind: 'work' }}]"),
        format!("[{build}, 5]"),
        "'build'".to_owned(),
    ];
    let time = "d'2026-11-25T10:00:00Z'";
    let mut rows = vec![format!(
        "OPTION IMPORT; INSERT INTO project {{ id: 'uwb', name: 'uwb', next_number: 300, \
         repos: [], created_at: {time} }};"
    )];
    for (number, steps) in (1..).zip(&steps) {
        let run = |end: &str| {
            format!(
                "{{ name: 'pr', version: {number}, step: 'build', since: '2026-11-24T12:00:00Z', \
                 round: 1, rounds: {{ build: 1 }}, heads: [], start: {{}}, evidence: {{}}, \
                 authors: ['mac:a'], breaches: 0{end} }}"
            )
        };
        rows.push(format!(
            "CREATE procedure:['uwb', 'pr', {number}] SET project = project:uwb, name = 'pr', \
             version = {number}, defined_by = 'mac:a', defined_at = {time}, \
             definition = {{ step: {steps} }}; {}{}",
            task_row(number, &[("procedure", &run(""))]),
            task_row(100 + number, &[("procedure", &run(", ended: 'done'"))]),
        ));
    }
    server.sql(&rows.concat()).await.unwrap();
    let line = run_finding(&rig, &server).await;
    let ids = (3..8).map(|n| format!("task:['uwb', {n}]"));
    let ids = ids.collect::<Vec<_>>().join(", ");
    assert!(
        line.ends_with(&format!(" 7 record(s): {ids}, ...")),
        "{line}"
    );
}

/// `verify` reads runs a page at a time, and a page of the largest a valid definition allows
/// fits in the longest answer it takes, in four-byte text and in three-byte. One more than a
/// page is read here, and the finding names the one on the second page. (The re-audit of
/// `4dd7fd1c` in PR #595: 50 to a page came to 24 MB, and `verify` said it couldn't reach
/// SurrealDB.)
#[tokio::test(flavor = "multi_thread")]
async fn a_page_of_the_largest_runs_is_read() {
    for text in ["\u{1f980}", "\u{2713}"] {
        let Some((server, rig)) = migrated().await else {
            return;
        };
        let mut run = largest_run(text);
        let size = run.to_string().len();
        assert!(size <= LARGEST_RUN, "{size}");
        run.as_object_mut().unwrap().remove("ended");
        let steps: Vec<_> = (0..16)
            .map(|n| json!({"name": format!("{n:0>64}"), "kind": "record"}))
            .collect();
        let time = "d'2026-11-25T10:00:00Z'";
        server
            .sql(&format!(
                "OPTION IMPORT; INSERT INTO project {{ id: 'uwb', name: 'uwb', \
                 next_number: 300, repos: [], created_at: {time} }}; \
                 CREATE procedure:['uwb', 'pr', 1] SET project = project:uwb, name = 'pr', \
                 version = 1, defined_by = 'mac:a', defined_at = {time}, definition = {};",
                json!({"step": steps})
            ))
            .await
            .unwrap();
        let last = u32::try_from(PAGE).unwrap() + 1;
        for number in 1..=last {
            if number == last {
                run["step"] = json!("gone");
            }
            let row = task_row(number, &[("procedure", &run.to_string())]);
            server.sql(&format!("OPTION IMPORT; {row}")).await.unwrap();
        }
        let line = run_finding(&rig, &server).await;
        assert!(
            line.ends_with(&format!(" 1 record(s): task:['uwb', {last}]")),
            "{line}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_table_and_a_missing_migration_record_are_findings() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    server
        .sql("REMOVE TABLE counter; DELETE schema_migration")
        .await
        .unwrap();
    let ran = rig.run(verify(&rig.manifest(0, 0))).await;
    assert_eq!(
        ran.out,
        "verify: table counter is missing\n\
         verify: the database records no schema migration, the manifest 21\n"
    );
    assert!(ran.result.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_manifest_of_another_schema_cant_be_checked() {
    let Some((_server, rig)) = migrated().await else {
        return;
    };
    let manifest = rig.dir.path().join("newer.json");
    std::fs::write(
        &manifest,
        json!({"schema_version": 22, "tasks": 0, "events": 0}).to_string(),
    )
    .unwrap();
    let error = rig.run(verify(&manifest)).await.err();
    assert!(
        matches!(error, AdminError::Verify(VerifyError::OtherSchema { .. })),
        "{error}"
    );
    assert_eq!(error.exit_code(), ExitCode::BadInput);
    assert!(chain(error).contains("this binary checks schema 21"));
}

#[tokio::test]
async fn an_older_manifest_is_not_verified_and_returns_exit_7_before_connecting() {
    let rig = Rig::new("127.0.0.1:1");
    // There is no password file and no database to contact.
    let manifest = rig.dir.path().join("older.json");
    std::fs::write(
        &manifest,
        json!({"schema_version": 0, "tasks": 0, "events": 0}).to_string(),
    )
    .unwrap();
    // Nor does a running `musterd` change that.
    let _musterd = rig.hold_socket_lock();
    let ran = rig.run(verify(&manifest)).await;
    assert!(
        ran.out.is_empty(),
        "a skipped export must never say verify passed"
    );
    let error = ran.err();
    assert!(
        matches!(error, AdminError::Verify(VerifyError::OlderSchema { .. })),
        "{error}"
    );
    assert_eq!(error.exit_code(), ExitCode::VersionMismatch);
    let shown = chain(error);
    assert!(
        shown.contains("not verified: skipped older schema 0"),
        "{shown}"
    );
    assert!(shown.contains("this binary checks schema 21"), "{shown}");
}

/// A renewal that extends a lease, and a blocker's or a parent's change, bump a task's
/// `rev` and record no event about it. A healthy database holds such tasks, and passes.
#[tokio::test(flavor = "multi_thread")]
async fn a_rev_bumped_without_an_event_passes() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let store = store(&rig, &server).await;
    let key = project(&store, "uwb").await;
    let waiting = task(&store, new_task(&key, "waiting")).await;
    let parent = task(&store, new_task(&key, "a parent")).await;
    let mut blocker = new_task(&key, "a blocker");
    blocker.blocks = vec![waiting.clone()];
    let blocker = task(&store, blocker).await;
    let mut child = new_task(&key, "a child");
    child.parent = Some(parent.clone());
    task(&store, child).await;
    let held = task(&store, new_task(&key, "held")).await;

    let lease = Lease::new(SignedDuration::from_hours(1)).unwrap();
    let request = ClaimRequest {
        target: ClaimTarget::Task(held.clone()),
        lease,
    };
    let granted = fresh(
        store
            .claim(&by("mac:w1"), request, &answered)
            .await
            .unwrap(),
    );
    let _ = fresh(
        store
            .renew(&by("mac:w1"), &held, &granted.token, lease, &answered)
            .await
            .unwrap(),
    );
    let request = CloseRequest {
        task: blocker.clone(),
        credential: Credential::NoToken,
        outcome: Outcome::Wontfix,
        duplicate_of: None,
        report: None,
    };
    fresh(
        store
            .close(&by("mac:orch"), request, &answered)
            .await
            .unwrap(),
    );
    let until = Timestamp::now() + SignedDuration::from_hours(24);
    fresh(
        store
            .defer(&by("mac:orch"), &parent, Some(until), &answered)
            .await
            .unwrap(),
    );

    // The dependant, the child and the held task really are ahead of their events.
    let ahead = rows(
        &server,
        "SELECT VALUE id FROM task WHERE rev > \
         math::max((SELECT VALUE task_rev FROM event WHERE task = $parent.id)) ORDER BY id",
    )
    .await;
    assert_eq!(
        ahead,
        json!(["task:['uwb', 1]", "task:['uwb', 4]", "task:['uwb', 5]"])
    );
    let (tasks, events) = counts(&server).await;
    rig.run(verify(&rig.manifest(tasks, events))).await.ok();

    // An unlink records an event on both ends, so the dependant is level with its events.
    let link = Link::new(LinkKind::Blocks, blocker, waiting).unwrap();
    fresh(
        store
            .unlink(&by("mac:orch"), link, &answered)
            .await
            .unwrap(),
    );
    let (tasks, events) = counts(&server).await;
    rig.run(verify(&rig.manifest(tasks, events))).await.ok();
}

/// A change to a roadmap bumps what it moves work into and out of, and records nothing about
/// either: here the root, and a task that isn't an epic and has nothing under it any more.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_roadmap_moves_work_between_passes() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let store = store(&rig, &server).await;
    let key = project(&store, "uwb").await;
    let over = task(&store, new_task(&key, "a parent")).await;
    let mut child = new_task(&key, "a child");
    child.parent = Some(over.clone());
    let child = task(&store, child).await;
    let root = roadmap(&store).await;
    let place = RoadmapChange::Place {
        task: child,
        to: Destination::Under(root.clone()),
    };
    let _ = plan(&store, place).await;
    let ahead = [&over, &root].map(|id| format!("task:['uwb', {}]", id.number));
    assert_eq!(ahead_of_their_events(&server).await, ahead);
    let (tasks, events) = counts(&server).await;
    rig.run(verify(&rig.manifest(tasks, events))).await.ok();
    // Only what the events say makes them level: without those they look torn, until they are so
    // old that the events may be archived.
    server
        .sql("OPTION IMPORT; DELETE event WHERE verb = 'placed';")
        .await
        .unwrap();
    let (tasks, events) = counts(&server).await;
    let manifest = rig.manifest(tasks, events);
    let ran = rig.run(verify(&manifest)).await;
    let told = "served by no task, as in a torn export, 2 record(s): ";
    assert!(
        ran.out.contains(told) && ahead.iter().all(|id| ran.out.contains(id)),
        "{}",
        ran.out
    );
    let _ = ran.err();
    let old = format!(
        "OPTION IMPORT; UPDATE {} SET updated_at = time::now() - 366d;",
        ahead.join(", ")
    );
    server.sql(&old).await.unwrap();
    rig.run(verify(&manifest)).await.ok();
}

/// A move whose tasks are in the export and whose event isn't: both epics are ahead of every event
/// that gives their revision, and the task isn't where its events say. That another move between
/// them has its event is no excuse.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_torn_from_its_event_is_a_finding() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let store = store(&rig, &server).await;
    let key = project(&store, "uwb").await;
    let epic = |title| NewTask {
        kind: TaskKind::Epic,
        ..new_task(&key, title)
    };
    let from = task(&store, epic("from")).await;
    let to = task(&store, epic("to")).await;
    let mut children = Vec::new();
    for title in ["moved", "moved after it"] {
        let mut child = new_task(&key, title);
        child.parent = Some(from.clone());
        children.push(task(&store, child).await);
    }
    for child in &children {
        let place = RoadmapChange::Place {
            task: child.clone(),
            to: Destination::Under(to.clone()),
        };
        let _ = plan(&store, place).await;
    }
    let (tasks, events) = counts(&server).await;
    rig.run(verify(&rig.manifest(tasks, events))).await.ok();

    let torn = format!(
        "OPTION IMPORT; DELETE event WHERE verb = 'placed' AND after.parent = '{to}' \
         AND task = task:['uwb', {}];",
        children[1].number
    );
    server.sql(&torn).await.unwrap();
    assert_eq!(counts(&server).await, (tasks, events - 1));
    let ran = rig.run(verify(&rig.manifest(tasks, events - 1))).await;
    assert_eq!(
        ran.out,
        "verify: task: rev ahead of the newest event that gives it, though never claimed, with \
         no blocker or parent and served by no task, as in a torn export, 2 record(s): \
         task:['uwb', 1] (rev 5, newest event 4), task:['uwb', 2] (rev 3, newest event 2)\n\
         verify: task: parent or rank other than its newest placed event records, as in a torn \
         export, 1 record(s): task:['uwb', 4] (under task:['uwb', 2], rank i001; its placed \
         event at rev 1: under task:['uwb', 1], no rank)\n"
    );
    let _ = ran.err();
}

/// A move between two phases of a roadmap, whose tasks are in the export and whose event isn't.
/// Both phases are under the root, which excuses their revisions, so only the place of the task
/// that moved tells. So it does of a new order in one phase, which changes no parent.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_torn_between_two_phases_under_a_root_is_a_finding() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let store = store(&rig, &server).await;
    let key = project(&store, "uwb").await;
    let mut phases = Vec::new();
    for title in ["Phase 1", "Phase 2"] {
        let epic = NewTask {
            kind: TaskKind::Epic,
            ..new_task(&key, title)
        };
        phases.push(task(&store, epic).await);
    }
    let root = RoadmapChange::Root {
        epic: RootEpic::New(Title::new("The plan").unwrap()),
        adopt: Adopt::These(phases.clone()),
    };
    let _ = plan(&store, root).await.unwrap();
    let mut tasks = Vec::new();
    for title in ["moved", "reordered", "stays"] {
        let mut child = new_task(&key, title);
        child.parent = Some(phases[0].clone());
        tasks.push(task(&store, child).await);
    }
    for (task, to) in [
        (&tasks[0], Destination::Under(phases[1].clone())),
        (&tasks[1], Destination::After(tasks[2].clone())),
    ] {
        let task = task.clone();
        let _ = plan(&store, RoadmapChange::Place { task, to }).await;
    }
    let (count, events) = counts(&server).await;
    rig.run(verify(&rig.manifest(count, events))).await.ok();

    let torn = [&tasks[0], &tasks[1]].map(|id| format!("task:['uwb', {}]", id.number));
    server
        .sql(&format!(
            "OPTION IMPORT; DELETE event WHERE verb = 'placed' AND after.reason = 'a plan' \
             AND task IN [{}];",
            torn.join(", ")
        ))
        .await
        .unwrap();
    assert_eq!(counts(&server).await, (count, events - 2));
    let ran = rig.run(verify(&rig.manifest(count, events - 2))).await;
    let told = "verify: task: parent or rank other than its newest placed event records, as in a \
                torn export, 2 record(s): ";
    assert!(ran.out.starts_with(told), "{}", ran.out);
    let was = "its placed event at rev 1: under task:['uwb', 1], no rank)";
    for (id, now) in torn.iter().zip([2, 1]) {
        let now = format!("{id} (under task:['uwb', {now}], rank ");
        assert!(ran.out.contains(&now), "{now}: {}", ran.out);
    }
    assert_eq!(ran.out.matches(was).count(), 2, "{}", ran.out);
    let error = ran.err();
    assert!(
        matches!(error, AdminError::ChecksFailed { findings: 1 }),
        "{error}"
    );
}

/// Two torn changes of one task's place that end where its newest event left it still pass, here an
/// unlink and a link back of a child with no rank: the task is where that event says, and the one
/// it is under was claimed, which excuses its revision. Only the backup's export guard refuses
/// such an export (docs/backup-and-recovery.md, "What catches a torn export").
#[tokio::test(flavor = "multi_thread")]
async fn a_torn_unlink_and_link_back_still_pass() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let store = store(&rig, &server).await;
    let key = project(&store, "uwb").await;
    let over = task(&store, new_task(&key, "a parent")).await;
    let _ = granted(&store, "mac:w1", &over).await;
    let mut child = new_task(&key, "a child");
    child.parent = Some(over.clone());
    let child = task(&store, child).await;
    let (tasks, events) = counts(&server).await;

    let edge = Link::new(LinkKind::ParentOf, over, child).unwrap();
    let orch = by("mac:orch");
    fresh(store.unlink(&orch, edge.clone(), &answered).await.unwrap());
    let orch = by("mac:orch");
    let _ = fresh(store.link(&orch, edge, &answered).await.unwrap());
    // Each wrote an event on both ends, and a `placed` event on the child.
    assert_eq!(counts(&server).await, (tasks, events + 6));
    // The parent was created, claimed and given its child, at revisions 1 to 3.
    let torn = "OPTION IMPORT; DELETE event WHERE (task = task:['uwb', 1] AND task_rev > 3) \
                OR (task = task:['uwb', 2] AND task_rev > 1);";
    server.sql(torn).await.unwrap();
    assert_eq!(counts(&server).await, (tasks, events));
    rig.run(verify(&rig.manifest(tasks, events))).await.ok();
}

/// An import may put a task that is here under one of its own. Its event of that is what keeps the
/// database sound: before it, the task's newest one says that it was taken out from under another.
#[tokio::test(flavor = "multi_thread")]
async fn an_import_over_a_task_that_is_here_passes() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let store = store(&rig, &server).await;
    let key = project(&store, "uwb").await;
    let over = task(&store, new_task(&key, "a parent")).await;
    let mut child = new_task(&key, "a child");
    child.parent = Some(over.clone());
    let child = task(&store, child).await;
    let link = Link::new(LinkKind::ParentOf, over, child.clone()).unwrap();
    fresh(
        store
            .unlink(&by("mac:orch"), link, &answered)
            .await
            .unwrap(),
    );
    let link = json!({"record": "link", "kind": "parent_of", "from": "lib-1", "to": child});
    let export = include_str!("../../../../../tests/golden/export.jsonl");
    let file = format!("{}{link}\n", export.replace("uwb", "lib"));
    let (lines, _) = crate::routes::decode_import(file.as_bytes()).unwrap();
    let report = store.import(&by("mac:orch"), &lines, &answered).await;
    let report = fresh(report.unwrap());
    assert_eq!((report.links, report.skipped_links.len()), (2, 0));

    let (tasks, events) = counts(&server).await;
    let out = rig.run(verify(&rig.manifest(tasks, events))).await.ok();
    assert_eq!(
        out,
        format!("verify passed: {tasks} tasks, {events} events\n")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_that_disagrees_with_its_events_is_a_finding() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let store = store(&rig, &server).await;
    let key = project(&store, "uwb").await;
    for title in ["behind", "ahead", "level"] {
        task(&store, new_task(&key, title)).await;
    }
    rows(&server, "UPDATE task:['uwb', 1] SET rev = 0").await;
    // Never claimed, and nothing blocks or parents it: only its own events raise its rev.
    rows(&server, "UPDATE task:['uwb', 2] SET rev = 2").await;
    rows(&server, &task_row(9, &[])).await;
    let (tasks, events) = counts(&server).await;
    let ran = rig.run(verify(&rig.manifest(tasks, events))).await;
    assert_eq!(
        ran.out,
        "verify: task: rev behind the newest event that gives it, as in a torn export, \
         1 record(s): task:['uwb', 1] (rev 0, newest event 1)\n\
         verify: task: rev ahead of the newest event that gives it, though never claimed, with \
         no blocker or parent and served by no task, as in a torn export, \
         1 record(s): task:['uwb', 2] (rev 2, newest event 1)\n\
         verify: task: no event, though every task keeps at least its newest, \
         1 record(s): task:['uwb', 9]\n"
    );
    let error = ran.err();
    assert!(
        matches!(error, AdminError::ChecksFailed { findings: 3 }),
        "{error}"
    );
}

/// The ids a store gives are read back, so a finding names the record a person can look up.
#[tokio::test(flavor = "multi_thread")]
async fn a_finding_names_a_task_by_its_record_id() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let store = store(&rig, &server).await;
    let key = project(&store, "uwb").await;
    let id: TaskId = task(&store, new_task(&key, "claimed, then broken")).await;
    claim(&store, "mac:w1", &id).await;
    // A root write that the schema takes, so only the claim check can see it.
    rows(&server, "UPDATE task:['uwb', 1] SET claim = NONE").await;
    let (tasks, events) = counts(&server).await;
    let ran = rig.run(verify(&rig.manifest(tasks, events))).await;
    assert_eq!(
        ran.out,
        "verify: task: in_progress with no claim, 1 record(s): task:['uwb', 1]\n"
    );
}

/// A request from `who` at `hours` past now: past a lease taken now, for a takeover or an
/// action on a claim whose lease ran out and the reaper hasn't ended.
fn later(who: &str, hours: i64) -> muster_store::WriteContext {
    let mut ctx = by(who);
    ctx.now += SignedDuration::from_hours(hours);
    ctx
}

/// Claims `id` for `who` now, with an hour's lease, and returns the grant.
async fn granted(store: &SurrealStore, who: &str, id: &TaskId) -> muster_store::ClaimGranted {
    let request = ClaimRequest {
        target: ClaimTarget::Task(id.clone()),
        lease: Lease::new(SignedDuration::from_hours(1)).unwrap(),
    };
    fresh(store.claim(&by(who), request, &answered).await.unwrap())
}

/// Every way the store changes a task's status or claim, and every write that bumps a
/// task's `rev` with no event: renewals, a claim by its own holder, takeovers, the reaper's
/// expiries and `expire-all`, revivals by a renewal and by a close, releases (one of a claim
/// the reaper ended), a block and unblock by the holder, a forced close, a reopen, an edit, a
/// link and an unlink, and the dependants and children of closed, blocked, reopened and
/// deferred tasks.
async fn every_change_of_state(store: &SurrealStore, key: &ProjectKey) {
    claims_that_end(store, key).await;
    Box::pin(live_claims_and_bumps(store, key)).await;
}

/// Takeovers, the reaper's expiries, revivals by a renewal and by a close, a release of a
/// claim the reaper ended, and `expire-all`.
async fn claims_that_end(store: &SurrealStore, key: &ProjectKey) {
    let lease = Lease::new(SignedDuration::from_hours(1)).unwrap();
    let new = |title: &str| new_task(key, title);

    // Claims whose leases run out, and what follows: the reaper's pass two hours on.
    let taken_over = task(store, new("taken over")).await;
    let _ = granted(store, "mac:w1", &taken_over).await;
    let expired = task(store, new("expired")).await;
    let _ = granted(store, "mac:w1", &expired).await;
    let revived = task(store, new("revived by renewing")).await;
    let revive = granted(store, "mac:w1", &revived).await;
    let released_late = task(store, new("released after the reaper")).await;
    let late = granted(store, "mac:w1", &released_late).await;
    let closed_after = task(store, new("closed by its holder after the reaper")).await;
    let holder = granted(store, "mac:w1", &closed_after).await;
    let request = ClaimRequest {
        target: ClaimTarget::Task(taken_over),
        lease,
    };
    let _ = fresh(
        store
            .claim(&later("mac:w2", 2), request, &answered)
            .await
            .unwrap(),
    );
    let reaped = store
        .expire_leases(Timestamp::now() + SignedDuration::from_hours(2))
        .await
        .unwrap();
    assert!(reaped.len() >= 3, "{reaped:?}");
    let _ = fresh(
        store
            .renew(&by("mac:w1"), &revived, &revive.token, lease, &answered)
            .await
            .unwrap(),
    );
    fresh(
        store
            .release(&by("mac:w1"), &released_late, &late.token, None, &answered)
            .await
            .unwrap(),
    );
    // A close by the holder of a claim the reaper ended revives it and ends it again.
    let request = CloseRequest {
        task: closed_after,
        credential: Credential::Token(holder.token),
        outcome: Outcome::Done,
        duplicate_of: None,
        report: None,
    };
    fresh(
        store
            .close(&by("mac:w1"), request, &answered)
            .await
            .unwrap(),
    );

    // `expire-all`, as after a restore, ends every live claim.
    let ended = task(store, new("ended by expire-all")).await;
    let _ = granted(store, "mac:w5", &ended).await;
    assert_ne!(store.expire_all(Timestamp::now()).await.unwrap(), []);
}

/// Renewals and a claim by the holder, a block and unblock by the holder, a deferral, and
/// what [`a_forced_close_and_reopen`] does.
async fn live_claims_and_bumps(store: &SurrealStore, key: &ProjectKey) {
    let lease = Lease::new(SignedDuration::from_hours(1)).unwrap();
    let new = |title: &str| new_task(key, title);

    // Live claims: renewed, claimed again by the holder, blocked and unblocked by it.
    let renewed = task(store, new("renewed")).await;
    let renew = granted(store, "mac:w3", &renewed).await;
    for _ in 0..3 {
        let _ = fresh(
            store
                .renew(&by("mac:w3"), &renewed, &renew.token, lease, &answered)
                .await
                .unwrap(),
        );
    }
    let _ = granted(store, "mac:w3", &renewed).await;
    let parent = task(store, new("a parent, blocked by its holder")).await;
    let mut child = new("its child");
    child.parent = Some(parent.clone());
    task(store, child).await;
    let hold = granted(store, "mac:w3", &parent).await;
    let request = BlockRequest {
        task: parent.clone(),
        credential: Credential::Token(hold.token),
        on: BlockedOn::External,
        reason: "a vendor".to_owned(),
    };
    fresh(
        store
            .block(&by("mac:w3"), request, &answered)
            .await
            .unwrap(),
    );
    fresh(
        store
            .unblock(&by("mac:orch"), &parent, &answered)
            .await
            .unwrap(),
    );
    let until = Timestamp::now() + SignedDuration::from_hours(24);
    fresh(
        store
            .defer(&by("mac:orch"), &parent, Some(until), &answered)
            .await
            .unwrap(),
    );
    a_forced_close_and_reopen(store, key, parent).await;
}

/// A forced close of a held task with a dependant, its reopen and an edit, then a link to
/// `other` and its unlink.
async fn a_forced_close_and_reopen(store: &SurrealStore, key: &ProjectKey, other: TaskId) {
    let new = |title: &str| new_task(key, title);
    let waiting = task(store, new("waiting")).await;
    let mut blocker = new("a blocker, held");
    blocker.blocks = vec![waiting];
    let blocker = task(store, blocker).await;
    let _ = granted(store, "mac:w4", &blocker).await;
    let request = CloseRequest {
        task: blocker.clone(),
        credential: Credential::Force,
        outcome: Outcome::Wontfix,
        duplicate_of: None,
        report: None,
    };
    fresh(
        store
            .close(&by("mac:orch"), request, &answered)
            .await
            .unwrap(),
    );
    fresh(
        store
            .reopen(
                &by("mac:orch"),
                &blocker,
                "not after all".to_owned(),
                &answered,
            )
            .await
            .unwrap(),
    );
    let edit = muster_store::TaskPatch {
        title: Some(muster_core::Title::new("a blocker, reopened").unwrap()),
        ..muster_store::TaskPatch::default()
    };
    fresh(
        store
            .edit_task(
                &by("mac:orch"),
                &blocker,
                edit,
                muster_store::EditGuard::RespectClaim,
                &answered,
            )
            .await
            .unwrap(),
    );
    // A link and its unlink, which record events on both ends.
    let link = Link::new(LinkKind::RelatesTo, blocker, other).unwrap();
    fresh(
        store
            .link(&by("mac:orch"), link.clone(), &answered)
            .await
            .unwrap(),
    );
    fresh(
        store
            .unlink(&by("mac:orch"), link, &answered)
            .await
            .unwrap(),
    );
}

/// The tasks whose `rev` is ahead of their newest event's, which a rule of strict equality
/// would fail.
async fn ahead_of_their_events(server: &ScratchServer) -> Vec<String> {
    let ahead = rows(
        server,
        "SELECT VALUE id FROM task WHERE rev > \
         math::max((SELECT VALUE task_rev FROM event WHERE task = $parent.id)) ORDER BY id",
    )
    .await;
    serde_json::from_value(ahead).unwrap()
}

/// A healthy database with every change of state the store makes, and every write that
/// bumps a `rev` silently, passes; and the status events are exactly those whose `after`
/// records a status.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_with_every_change_of_state_agrees_with_its_status_events() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let store = store(&rig, &server).await;
    everything(&store).await;
    Box::pin(every_change_of_state(&store, &"uwb".parse().unwrap())).await;

    // The store wrote every verb, and `after.status` on exactly the status verbs.
    let verbs = rows(
        &server,
        "SELECT verb, after.status != NONE AS records_status FROM event GROUP BY verb, \
         records_status ORDER BY verb",
    )
    .await;
    let mut expected: Vec<_> = [
        "blocked",
        "claimed",
        "closed",
        "created",
        "deferred",
        "edited",
        "expired",
        "linked",
        "note_added",
        "placed",
        "released",
        "reopened",
        "revived",
        "unblocked",
        "unlinked",
    ]
    .into_iter()
    .map(
        |verb| json!({"verb": verb, "records_status": status_verbs().any(|status| status == verb)}),
    )
    .collect();
    expected.sort_by_key(|row| row["verb"].as_str().unwrap().to_owned());
    assert_eq!(verbs, json!(expected));
    // A revival by a close, and a takeover's `expired`, are among them.
    let revived_by_close = rows(
        &server,
        "SELECT VALUE task FROM event WHERE verb = 'revived' AND after.claim.lease_until = NONE",
    )
    .await;
    assert_eq!(
        revived_by_close.as_array().unwrap().len(),
        1,
        "{revived_by_close}"
    );
    let takeover = rows(
        &server,
        "SELECT VALUE task FROM event WHERE verb = 'expired' AND after.status = 'in_progress'",
    )
    .await;
    assert_eq!(takeover.as_array().unwrap().len(), 1, "{takeover}");

    // Renewals and a holder's repeat claim, a block's and a deferral's bumps of a child, and
    // a close's and a reopen's of a dependant left tasks ahead of their events.
    let ahead = ahead_of_their_events(&server).await;
    assert_eq!(
        ahead,
        ["task:['uwb', 11]", "task:['uwb', 13]", "task:['uwb', 14]"],
        "renewed, child, waiting"
    );
    let (tasks, events) = counts(&server).await;
    let out = rig.run(verify(&rig.manifest(tasks, events))).await.ok();
    assert_eq!(
        out,
        format!("verify passed: {tasks} tasks, {events} events\n")
    );
}

/// A database with every change of state the store makes, archived as the archive job
/// would a year and more on, still passes `verify`: the archive keeps each task's newest
/// event, its newest status event and its newest `placed` event, which is all the revision, state
/// and place checks read (docs/backup-and-recovery.md, "Event retention").
///
/// The events were written now, and the `append_only` guard allows a delete only below a
/// cut-off within a minute of SurrealDB's clock less 365 days, so the store's own delete
/// can't take them. The store selects them by a clock 800 days on; root lifts the guard,
/// deletes exactly that selection and puts the guard back from its migration, so the schema
/// check still passes. That the guard and the delete keep what the selection keeps is
/// `muster-store`'s `tests/archive.rs`.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_with_every_change_of_state_passes_after_the_archive() {
    // The tasks with a `placed` event, which the archive leaves each of them.
    const PLACED: &str = "SELECT task FROM event WHERE verb = 'placed' GROUP BY task ORDER BY task";
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let store = store(&rig, &server).await;
    everything(&store).await;
    Box::pin(every_change_of_state(&store, &"uwb".parse().unwrap())).await;
    let (_, before) = counts(&server).await;
    let placed = json!([{"task": "task:['uwb', 2]"}, {"task": "task:['uwb', 13]"}]);
    assert_eq!(rows(&server, PLACED).await, placed);

    let later = Timestamp::now() + SignedDuration::from_hours(24 * 800);
    let selected = store
        .archivable_events(later, None, core::num::NonZeroU32::new(10_000).unwrap())
        .await
        .unwrap();
    assert!(!selected.has_more);
    let ids: Vec<String> = selected
        .events
        .iter()
        .map(|e| format!("event:`{}`", e.id.as_str()))
        .collect();
    server
        .sql("REMOVE EVENT append_only ON event")
        .await
        .unwrap();
    server
        .sql(&format!("DELETE [{}] RETURN NONE", ids.join(", ")))
        .await
        .unwrap();
    server
        .sql(include_str!(
            "../../../../../schema/migrations/0003_event_archive.surql"
        ))
        .await
        .unwrap();

    // Most of the history went, and each task kept one to three events: its newest, its newest
    // status event and its newest `placed` event, if it has one. They may be the same.
    let (tasks, events) = counts(&server).await;
    assert_eq!(events + u64::try_from(ids.len()).unwrap(), before);
    assert!(events < before / 2, "{events} of {before} kept");
    let kept = rows(
        &server,
        "SELECT VALUE n FROM (SELECT task, count() AS n FROM event WHERE task != NONE \
         GROUP BY task)",
    )
    .await;
    let kept: Vec<u64> = serde_json::from_value(kept).unwrap();
    assert_eq!(u64::try_from(kept.len()).unwrap(), tasks);
    assert!(kept.iter().all(|n| (1..=3).contains(n)), "{kept:?}");
    assert_eq!(rows(&server, PLACED).await, placed);
    let out = rig.run(verify(&rig.manifest(tasks, events))).await.ok();
    assert_eq!(
        out,
        format!("verify passed: {tasks} tasks, {events} events\n")
    );
}

/// The tears a torn export from 4.0.1 would make, which write `event` before `task`: a
/// claim, a takeover and a release whose task write is in the export and whose events
/// aren't. Each task was claimed, so the `rev` check can't see them; the state check does.
/// A note torn the same way, on a claimed task, changes no state: the backup's export guard
/// is what refuses that export.
#[tokio::test(flavor = "multi_thread")]
async fn a_torn_claim_takeover_or_release_is_a_finding() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let store = store(&rig, &server).await;
    let key = project(&store, "uwb").await;
    let torn_claim = task(&store, new_task(&key, "torn claim")).await;
    let taken_over = task(&store, new_task(&key, "torn takeover")).await;
    let _ = granted(&store, "mac:w1", &taken_over).await;
    let released = task(&store, new_task(&key, "torn release")).await;
    let release = granted(&store, "mac:w1", &released).await;
    let noted = task(&store, new_task(&key, "torn note")).await;
    let _ = granted(&store, "mac:w1", &noted).await;
    let (tasks, events) = counts(&server).await;
    rig.run(verify(&rig.manifest(tasks, events))).await.ok();

    claim(&store, "mac:w2", &torn_claim).await;
    let request = ClaimRequest {
        target: ClaimTarget::Task(taken_over.clone()),
        lease: Lease::new(SignedDuration::from_hours(1)).unwrap(),
    };
    let _ = fresh(
        store
            .claim(&later("mac:w2", 2), request, &answered)
            .await
            .unwrap(),
    );
    fresh(
        store
            .release(&by("mac:w1"), &released, &release.token, None, &answered)
            .await
            .unwrap(),
    );
    fresh(
        store
            .add_note(
                &by("mac:w1"),
                &noted,
                NoteKind::Progress,
                "halfway".to_owned(),
                None,
                &answered,
            )
            .await
            .unwrap(),
    );
    // The export holds each task's write and not the events it recorded.
    rows(&server, "REMOVE EVENT append_only ON event").await;
    for (id, verbs) in [
        (&torn_claim, "'claimed'"),
        (&taken_over, "'expired', 'claimed'"),
        (&released, "'released'"),
        (&noted, "'note_added'"),
    ] {
        let deleted = rows(
            &server,
            &format!(
                "DELETE event WHERE task = task:['uwb', {n}] AND verb IN [{verbs}] AND task_rev = \
                 math::max((SELECT VALUE task_rev FROM event WHERE task = task:['uwb', {n}])) \
                 RETURN BEFORE",
                n = id.number.get()
            ),
        )
        .await;
        assert_eq!(
            deleted.as_array().unwrap().len(),
            verbs.split(", ").count(),
            "{deleted}"
        );
    }
    // The `rev` check alone sees nothing: each task was claimed.
    assert_eq!(ahead_of_their_events(&server).await.len(), 4);
    let (tasks, events) = counts(&server).await;
    let ran = rig.run(verify(&rig.manifest(tasks, events))).await;
    assert_eq!(
        ran.out,
        "verify: task: status or claim_epoch other than its newest status event records, as \
         in a torn export, 3 record(s): \
         task:['uwb', 1] (in_progress, claim_epoch 1; its created event at rev 1: open), \
         task:['uwb', 2] (in_progress, claim_epoch 2; its claimed event at rev 2: \
         in_progress, epoch 1), \
         task:['uwb', 3] (open, claim_epoch 1; its claimed event at rev 2: in_progress, \
         epoch 1)\n"
    );
    let error = ran.err();
    assert!(
        matches!(error, AdminError::ChecksFailed { findings: 1 }),
        "{error}"
    );
}

/// A database with every state the store makes, exported and imported into an empty one
/// through the export's encoder and the import's decoder: the copy holds the same projects,
/// tasks (but for their claims and the database's clocks), links and notes, and passes
/// `verify` (docs/procedures.md, "Export, import and restore").
#[tokio::test(flavor = "multi_thread")]
async fn an_import_of_an_export_reproduces_it_and_passes_verify() {
    let Some((source_server, source_rig)) = migrated().await else {
        return;
    };
    let source = store(&source_rig, &source_server).await;
    everything(&source).await;
    let _ = roadmap(&source).await;
    Box::pin(every_change_of_state(&source, &"uwb".parse().unwrap())).await;
    let page = core::num::NonZeroU32::new(1000).unwrap();
    let mut pages = source.export(page, core::num::NonZeroU64::MAX);
    let mut file = Vec::new();
    while let Some(next) = pages.next().await {
        file.extend_from_slice(&crate::routes::export_lines(&next.unwrap()).unwrap());
    }
    let before = source
        .export(page, core::num::NonZeroU64::MAX)
        .collect()
        .await
        .unwrap();

    let Some((server, rig)) = migrated().await else {
        return;
    };
    let copy = store(&rig, &server).await;
    let (lines, _) = crate::routes::decode_import(&file).unwrap();
    let report = fresh(
        copy.import(&by("mac:orch"), &lines, &answered)
            .await
            .unwrap(),
    );
    assert!(report.skipped_links.is_empty(), "{report:?}");
    assert_eq!(usize::try_from(report.links).unwrap(), before.links.len());

    let after = copy
        .export(page, core::num::NonZeroU64::MAX)
        .collect()
        .await
        .unwrap();
    let held = before
        .tasks
        .iter()
        .filter(|t| t.status() == muster_core::Status::InProgress)
        .count();
    assert!(held > 0, "the file has a held task to import as open");
    assert!(before.projects.iter().any(|p| p.roadmap.is_some()));
    assert!(before.tasks.iter().any(|t| t.rank.is_some()));
    let carried = |tasks: &[muster_core::Task]| -> Vec<serde_json::Value> {
        tasks
            .iter()
            .map(|task| {
                let mut view = serde_json::to_value(muster_api::TaskView::exported(task)).unwrap();
                let fields = view.as_object_mut().unwrap();
                for key in ["claim", "last_claim", "created_at", "updated_at"] {
                    fields.remove(key);
                }
                if fields["status"] == "in_progress" {
                    fields["status"] = "open".into();
                }
                view
            })
            .collect()
    };
    assert_eq!(carried(&after.tasks), carried(&before.tasks));
    assert!(
        after
            .tasks
            .iter()
            .all(|t| t.claim().is_none() && t.last_claim().is_none())
    );
    let projects = |projects: &[muster_core::Project]| -> Vec<muster_core::Project> {
        projects
            .iter()
            .map(|p| muster_core::Project {
                created_at: Timestamp::UNIX_EPOCH,
                ..p.clone()
            })
            .collect()
    };
    assert_eq!(projects(&after.projects), projects(&before.projects));
    assert_eq!(after.links, before.links);
    assert_eq!(after.notes, before.notes);

    let (tasks, events) = counts(&server).await;
    let out = rig.run(verify(&rig.manifest(tasks, events))).await.ok();
    assert_eq!(
        out,
        format!("verify passed: {tasks} tasks, {events} events\n")
    );
}
