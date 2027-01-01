//! `verify`, `restore-test`, the archive and an import on a database that holds procedure
//! definitions, runs and decisions, all written by the store (docs/procedures.md, "Export,
//! import and restore").

#[path = "../../../../muster-store/tests/support/runs.rs"]
mod support;

use std::path::{Path, PathBuf};

use futures_util::{StreamExt as _, stream};
use jiff::{SignedDuration, Timestamp};
use muster_core::TaskId;
use muster_store::{Store, SurrealStore};
use muster_testkit::surreal::ScratchServer;
use serde_json::{Value, json};
use support::{Runs, every_kind_of_run, record};

use super::restore::export_of;
use super::verify::counts;
use super::{Rig, answered, by, chain, fresh, migrated, project, rows, store};
use crate::admin::Admin;
use crate::admin::error::AdminError;
use crate::admin::sql::Endpoint;
use crate::admin::surreal_cli::{self, Login};

/// A migrated server whose project `uwb` has every kind of run.
async fn with_runs() -> Option<(ScratchServer, Rig, SurrealStore, Runs)> {
    let (server, rig) = migrated().await?;
    let store = store(&rig, &server).await;
    let _ = project(&store, "uwb").await;
    support::define(&store, &support::pr()).await;
    // Boxed: the seeding holds many tasks, which made every caller's future a large one.
    let runs = Box::pin(every_kind_of_run(&store)).await;
    Some((server, rig, store, runs))
}

/// What `verify` prints of the database as it is, and how it ends.
async fn verified(server: &ScratchServer, rig: &Rig) -> (String, Result<(), String>) {
    let (tasks, events) = counts(server).await;
    let manifest = rig.manifest(tasks, events);
    let ran = rig.run(Admin::Verify { manifest }).await;
    (ran.out, ran.result.map_err(chain))
}

async fn passes(server: &ScratchServer, rig: &Rig) {
    let (out, result) = verified(server, rig).await;
    assert!(out.starts_with("verify passed: "), "{out}{result:?}");
}

/// Every row of what a backup has to carry, as root reads them.
async fn everything_held(server: &ScratchServer) -> Vec<Value> {
    let mut held = Vec::new();
    for table in ["project", "procedure", "task", "event", "note"] {
        held.push(rows(server, &format!("SELECT * FROM {table} ORDER BY id")).await);
    }
    held
}

fn restore_test(file: PathBuf, manifest: &Path) -> Admin {
    Admin::RestoreTest {
        file,
        manifest: manifest.to_owned(),
    }
}

/// The hourly export of a database with every kind of run passes its restore test, and what it
/// restores is the database: every definition, run and decision, and every event about them.
#[tokio::test(flavor = "multi_thread")]
async fn a_restored_export_holds_every_definition_run_and_decision_with_its_history() {
    let Some((server, rig, _, runs)) = with_runs().await else {
        return;
    };
    passes(&server, &rig).await;
    let (export, manifest) = export_of(&server, &rig).await;
    let out = rig.run(restore_test(export.clone(), &manifest)).await.ok();
    assert!(out.starts_with("verify passed: "), "{out}");

    let Some(restored) = super::server(muster_testkit::surreal::Provision::Muster).await else {
        return;
    };
    let copy = Rig::of(&restored);
    surreal_cli::import(
        &surreal_cli::binary(&copy.env),
        &Endpoint::parse(&copy.loaded().database_url).unwrap(),
        Login::Root {
            password: &restored.root().password,
        },
        &export,
    )
    .await
    .unwrap();
    let held = everything_held(&server).await;
    assert_eq!(everything_held(&restored).await, held);
    assert_eq!(held[1].as_array().unwrap().len(), 4, "the definitions");
    passes(&restored, &copy).await;
    // The guard holds on the restored records, and the runs go on.
    let changed = restored
        .sql("UPDATE procedure:['uwb', 'pr', 1] SET defined_by = 'mac:x'")
        .await;
    assert!(changed.is_err(), "{changed:?}");
    let store = store(&copy, &restored).await;
    let held = support::claim(&store, support::SECOND, &runs.audited.1).await;
    let pass = support::passing(&runs.audited.0, "audit", &support::sha(1));
    let pass = support::with(pass, support::token(&held));
    let auditor = support::at(support::SECOND);
    let moved = support::send(&store, &auditor, pass).await.unwrap();
    assert_eq!(support::run_of(&moved).step, "merge");
    passes(&restored, &copy).await;
}

/// A statement that damages a restored database, how many events it deletes, and what each
/// finding it makes says: how it starts, and what it names.
#[derive(Clone)]
struct Damage {
    statement: String,
    events: u64,
    findings: Vec<(&'static str, String)>,
}

const RUN: &str = "task: step, round or ended other than its newest procedure event records";
const LOST: &str = "task: a procedure run that doesn't read as one or whose definition is missing";
const DEFINITION: &str = "procedure: a definition that doesn't read as one";
const SERVES: &str = "task: serves a task that doesn't exist";
const AWAITS: &str = "task: awaits a task that doesn't exist or doesn't serve its run";
const UNAWAITED: &str = "task: a live run at a task step that awaits no task";
const DECISIONS: &str = "task: decisions other than its newest decision event records";

fn damage(statement: String, findings: Vec<(&'static str, String)>) -> Damage {
    Damage {
        statement,
        events: 0,
        findings,
    }
}

fn damaged_runs(runs: &Runs) -> Vec<Damage> {
    let set = |id: &TaskId, what: &str| format!("UPDATE {} SET {what};", record(id));
    let run = |id: &TaskId, what: &str, stands: &str| {
        damage(
            set(id, what),
            vec![(RUN, format!("{} ({stands}", record(id)))],
        )
    };
    vec![
        run(
            &runs.reset.0,
            "procedure.step = 'build'",
            "build round 2; its step_reset event",
        ),
        run(
            &runs.detached,
            "procedure.ended = NONE",
            "build round 1; its procedure_detached event",
        ),
        run(
            &runs.done.0,
            "procedure.ended = 'detached'",
            "issue round 1, detached; its step_passed event",
        ),
        run(
            &runs.breached,
            "procedure = NONE",
            "no run; its step_breached event",
        ),
        Damage {
            events: 1,
            ..damage(
                format!(
                    "DELETE event WHERE task = {} AND verb = 'procedure_started';",
                    record(&runs.working)
                ),
                vec![(
                    RUN,
                    format!(
                        "{} (build round 1; no procedure event)",
                        record(&runs.working)
                    ),
                )],
            )
        },
    ]
}

fn damaged_audits(runs: &Runs) -> Vec<Damage> {
    let (audited, audit) = (record(&runs.audited.0), record(&runs.audited.1));
    let (void, waits) = (record(&runs.reset.1), format!("{audited} (awaits {audit})"));
    vec![
        damage(
            format!("UPDATE {audited} SET procedure.round = 2;"),
            vec![
                (AWAITS, waits.clone()),
                (
                    RUN,
                    format!("{audited} (audit round 2; its step_passed event"),
                ),
            ],
        ),
        damage(
            format!("UPDATE {audit} SET serves = NONE;"),
            vec![(AWAITS, waits.clone())],
        ),
        damage(
            format!("UPDATE {audit} SET serves.step = 'ci';"),
            vec![(AWAITS, waits)],
        ),
        damage(
            format!("UPDATE {audited} SET procedure.awaits = 'uwb-99';"),
            vec![(AWAITS, format!("{audited} (awaits task:['uwb', 99])"))],
        ),
        damage(
            format!("UPDATE {audited} SET procedure.awaits = NONE;"),
            vec![(UNAWAITED, audited)],
        ),
        damage(
            format!("UPDATE {void} SET serves.task = task:['uwb', 99];"),
            vec![(SERVES, void)],
        ),
    ]
}

fn damaged_decisions(runs: &Runs) -> Vec<Damage> {
    let asked = record(&runs.asked);
    let answered = "decisions[1].answer = 'yes', decisions[1].answered_by = 'mac:human', \
                    decisions[1].answered_at = time::now()";
    let mut damages: Vec<Damage> = [
        "decisions = NONE",
        answered,
        "decisions = array::remove(decisions, 0)",
    ]
    .into_iter()
    .map(|what| {
        damage(
            format!("UPDATE {asked} SET {what};"),
            vec![(DECISIONS, asked.clone())],
        )
    })
    .collect();
    // On a task that was claimed, whose lost events nothing else tells.
    let waiting = record(&runs.waiting);
    damages.push(Damage {
        events: 3,
        ..damage(
            format!(
                "DELETE event WHERE task = {waiting} AND string::starts_with(verb, 'decision');"
            ),
            vec![(DECISIONS, waiting)],
        )
    });
    damages
}

fn damaged_definitions(runs: &Runs) -> Vec<Damage> {
    let chore = "procedure:['uwb', 'chore', 1]";
    let mut damages: Vec<Damage> = [
        "definition.step[0].kind = 'later'",
        "definition.step[0].next = 'gone'",
        "definition.name = 'other'",
        "definition = {}",
        "version = 2",
    ]
    .into_iter()
    .map(|what| {
        damage(
            format!("UPDATE {chore} SET {what};"),
            vec![(DEFINITION, chore.to_owned())],
        )
    })
    .collect();
    damages.push(damage(
        "DELETE procedure:['uwb', 'pr', 2];".to_owned(),
        vec![(LOST, record(&runs.restarted))],
    ));
    // An ended run's is as much a part of its history.
    damages.push(damage(
        format!(
            "UPDATE {} SET procedure.version = 9;",
            record(&runs.abandoned)
        ),
        vec![(LOST, record(&runs.abandoned))],
    ));
    damages
}

/// `restore-test` fails for each way an export can have lost or mixed up a definition, a run,
/// a decision or a spawned task, with a finding that names it and no other. The damage is at
/// the end of a real export, so it is imported with it, past every guard and field check.
#[tokio::test(flavor = "multi_thread")]
async fn restore_test_names_each_damaged_definition_run_audit_and_decision() {
    let Some((server, rig, _, runs)) = with_runs().await else {
        return;
    };
    let (export, _) = export_of(&server, &rig).await;
    let whole = std::fs::read_to_string(&export).unwrap();
    let (tasks, events) = counts(&server).await;
    let damages = [
        damaged_runs(&runs),
        damaged_audits(&runs),
        damaged_decisions(&runs),
        damaged_definitions(&runs),
    ]
    .concat();
    assert_eq!(damages.len(), 22);
    let test = async |(number, damage): (usize, Damage)| {
        let Damage {
            statement,
            events: gone,
            findings,
        } = damage;
        let file = rig.dir.path().join(format!("damaged-{number}.surql"));
        std::fs::write(&file, format!("{whole}\n{statement}\n")).unwrap();
        let ran = rig
            .run(restore_test(file, &rig.manifest(tasks, events - gone)))
            .await;
        let out = ran.out.clone();
        let error = ran.err();
        assert!(
            matches!(error, AdminError::ChecksFailed { .. }),
            "{statement}: {}",
            chain(error)
        );
        assert_eq!(out.lines().count(), findings.len(), "{statement}\n{out}");
        for (says, names) in &findings {
            let named = |line: &str| {
                line.starts_with(&format!("verify: {says}"))
                    && line.contains("1 record(s): ")
                    && line.contains(names)
            };
            assert!(
                out.lines().any(named),
                "{statement}\nwants {says}: {names}\n{out}"
            );
        }
    };
    // Each starts a SurrealDB of its own: a few at a time.
    stream::iter(damages.into_iter().enumerate())
        .for_each_concurrent(4, test)
        .await;
}

/// The archive keeps what `verify` reads of a run and of decisions, however old they are: with
/// all it may take gone, each task keeps its newest procedure event and its newest decision
/// event.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_with_runs_passes_after_the_archive() {
    let Some((server, rig, store, _)) = with_runs().await else {
        return;
    };
    let later = Timestamp::now() + SignedDuration::from_hours(24 * 800);
    let limit = core::num::NonZeroU32::new(10_000).unwrap();
    let selected = store.archivable_events(later, None, limit).await.unwrap();
    assert!(!selected.has_more && selected.events.len() > 20);
    let ids: Vec<String> = selected
        .events
        .iter()
        .map(|e| format!("event:`{}`", e.id.as_str()))
        .collect();
    // The guard takes a delete only by today's clock (`verify.rs`'s test of the archive).
    server
        .sql("REMOVE EVENT append_only ON event")
        .await
        .unwrap();
    server
        .sql(&format!("DELETE [{}] RETURN NONE", ids.join(", ")))
        .await
        .unwrap();
    passes(&server, &rig).await;
}

/// The whole database over the wire: `GET /v1/export`'s lines, read as `POST /v1/import` reads
/// them, make a database that `verify` passes and whose own export is the same but for the
/// claims and the spawned tasks that ended with them.
#[tokio::test(flavor = "multi_thread")]
async fn an_import_of_an_export_with_runs_passes_verify() {
    let Some((_source_server, _, source, runs)) = with_runs().await else {
        return;
    };
    let file = lines(&source).await;
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let copy = store(&rig, &server).await;
    let (read, _) = crate::routes::decode_import(&file).unwrap();
    let _ = fresh(
        copy.import(&by("mac:orch"), &read, &answered)
            .await
            .unwrap(),
    );
    passes(&server, &rig).await;
    let (export, manifest) = export_of(&server, &rig).await;
    let out = rig.run(restore_test(export, &manifest)).await.ok();
    assert!(out.starts_with("verify passed: "), "{out}");

    let records = |file: &[u8]| -> Vec<Value> {
        file.split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| {
                let mut line: Value = serde_json::from_slice(line).unwrap();
                let fields = line.as_object_mut().unwrap();
                if fields["record"] == "task" || fields["record"] == "project" {
                    fields.remove("created_at");
                }
                for gone in ["updated_at", "claim", "last_claim"] {
                    fields.remove(gone);
                }
                line
            })
            .collect()
    };
    let void: Vec<TaskId> = [
        &runs.reset.1,
        &runs.nested.1,
        &runs.nested.2,
        &runs.done.1,
        // The audit that passed, and which its auditor holds still.
        &audit_of(&source, &runs.waiting).await,
    ]
    .map(Clone::clone)
    .into();
    let mut expected = records(&file);
    for line in expected.iter_mut().filter(|line| line["record"] == "task") {
        let id: TaskId = line["id"].as_str().unwrap().parse().unwrap();
        if void.contains(&id) {
            line["status"] = json!("closed");
            line["outcome"] = json!("superseded");
        } else if line["status"] == "in_progress" {
            line["status"] = json!("open");
        }
        if id == runs.nested.1 {
            line["procedure"]["ended"] = json!("abandoned");
            line["procedure"].as_object_mut().unwrap().remove("awaits");
        }
    }
    assert_eq!(records(&lines(&copy).await), expected);
}

async fn audit_of(store: &SurrealStore, task: &TaskId) -> TaskId {
    let filter = muster_store::TaskFilter::default();
    let tasks = store.tasks(&filter).await.unwrap();
    let serves =
        |t: &&muster_core::Task| t.serves.as_ref().is_some_and(|served| served.task == *task);
    tasks.iter().find(serves).unwrap().id.clone()
}

/// The export's lines as `GET /v1/export?procedures=true` writes them.
async fn lines(store: &SurrealStore) -> Vec<u8> {
    let page = core::num::NonZeroU32::new(1000).unwrap();
    let mut pages = store.export(page, core::num::NonZeroU64::MAX);
    let mut file = Vec::new();
    while let Some(next) = pages.next().await {
        file.extend_from_slice(&crate::routes::export_lines(&next.unwrap()).unwrap());
    }
    file
}

/// An import applies no field types, so `verify` finds a decision or a `serves` that doesn't
/// fit its own; a key the type doesn't have is refused by the import itself, as an undeclared
/// field is.
#[tokio::test(flavor = "multi_thread")]
async fn a_field_that_doesnt_fit_its_type_is_a_finding_or_refused() {
    let Some((server, rig, _, runs)) = with_runs().await else {
        return;
    };
    let (export, manifest) = export_of(&server, &rig).await;
    let whole = std::fs::read_to_string(&export).unwrap();
    let asked = record(&runs.asked);
    let audit = record(&runs.audited.1);
    let test = async |number: u32, statement: String| {
        let file = rig.dir.path().join(format!("mistyped-{number}.surql"));
        std::fs::write(&file, format!("{whole}\n{statement}\n")).unwrap();
        let ran = rig.run(restore_test(file, &manifest)).await;
        (ran.out.clone(), ran.err())
    };
    for (number, field, statement) in [
        (
            1,
            "decisions",
            format!("UPDATE {asked} SET decisions[0].n = 'one';"),
        ),
        (
            2,
            "serves",
            format!(
                "UPDATE {audit} SET serves = {{ task: {}, step: 'audit' }};",
                record(&runs.audited.0)
            ),
        ),
    ] {
        let (out, error) = test(number, statement).await;
        assert!(
            out.contains(&format!("verify: task.{field} doesn't fit"))
                && matches!(error, AdminError::ChecksFailed { .. }),
            "{field}: {out}{}",
            chain(error)
        );
    }
    let surprise = format!("UPDATE {asked} SET decisions[0].surprise = true;");
    let (out, error) = test(3, surprise).await;
    assert!(
        matches!(
            error,
            AdminError::Surreal(surreal_cli::SurrealCliError::Failed { .. })
        ),
        "{out}{}",
        chain(error)
    );
}
