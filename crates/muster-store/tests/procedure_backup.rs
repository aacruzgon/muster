//! Definitions, runs and decisions through `Store::export_scoped` and `Store::import`, on a
//! real SurrealDB 4.0.1 (docs/procedures.md, "Export, import and restore"). What each line of a
//! file is refused for is tested in `musterd`'s `routes/tests/import.rs`, and `verify` on an
//! imported database in its `admin/tests/runs.rs`.

#[path = "support/runs.rs"]
mod runs;
#[path = "support/runtime.rs"]
mod runtime;

use core::num::{NonZeroU32, NonZeroU64};
use std::collections::BTreeSet;

use muster_core::{
    ExitCode, Link, LinkKind, NoteKind, Outcome, ProjectKey, ProjectName, RunEnd, Status, Task,
    TaskId, TaskState,
};
use muster_store::{
    ExportScope, ExportSnapshot, ImportFile, Imported, Missing, ReadyQuery, Store, StoreError,
    SurrealStore, Written,
};
use muster_testkit::mem::{MemClock, MemStore};
use muster_testkit::surreal::{ScratchServer, Storage};
use runs::*;
use runtime::run;
use serde_json::json;

const PAGES: [u32; 4] = [1, 2, 3, 1000];

async fn export<S: Store>(store: &S, scope: ExportScope, page: u32) -> ExportSnapshot {
    let page = NonZeroU32::new(page).unwrap();
    store
        .export_scoped(scope, page, NonZeroU64::MAX)
        .collect()
        .await
        .unwrap()
}

fn only(project: &str) -> ExportScope {
    ExportScope {
        project: Some(project.parse().unwrap()),
        procedures: true,
    }
}

/// The export as a file's lines, whose claims `musterd` leaves out: a held task comes in open.
fn file(export: &ExportSnapshot) -> ImportFile {
    fn numbered<T: Clone>(from: usize, records: &[T]) -> Vec<(usize, T)> {
        (from..).zip(records.iter().cloned()).collect()
    }
    let tasks: Vec<Task> = export
        .tasks
        .iter()
        .map(|task| {
            let mut parts = task.clone().into_parts();
            parts.last_claim = None;
            if matches!(parts.state, TaskState::InProgress(_)) {
                parts.state = TaskState::Open;
            }
            Task::new(parts).unwrap()
        })
        .collect();
    let first = 1 + export.projects.len();
    let task = first + export.procedures.len();
    let link = task + tasks.len();
    ImportFile {
        projects: numbered(1, &export.projects),
        procedures: numbered(first, &export.procedures),
        tasks: numbered(task, &tasks),
        links: numbered(link, &export.links),
        notes: numbered(link + export.links.len(), &export.notes),
    }
}

/// `tasks` without the two times the database sets.
fn timeless(tasks: &[Task]) -> Vec<Task> {
    tasks
        .iter()
        .map(|task| {
            let mut parts = task.clone().into_parts();
            parts.created_at = t0();
            parts.updated_at = t0();
            Task::new(parts).unwrap()
        })
        .collect()
}

async fn bring<S: Store>(store: &S, file: &ImportFile) -> Result<Written<Imported>, StoreError> {
    store.import(&at(ORCH), file, &response).await
}

fn mem() -> MemStore {
    MemStore::new(MemClock::new(t0()))
}

/// Every definition, run and decision comes back as it was, on both engines and at every page
/// size, and as `MemStore` has them. The spawned tasks nobody could hold again are closed, each
/// task has the events `verify` reads, and the runs go on from where they were.
#[test]
fn an_import_brings_back_every_definition_run_and_decision() {
    for storage in [Storage::Memory, Storage::SurrealKv] {
        run(move || async move {
            let Some((_source, store)) = setup_on(storage).await else {
                return;
            };
            let runs = every_kind_of_run(&store).await;
            let whole = export(&store, ExportScope::WHOLE, 1000).await;
            for page in PAGES {
                assert_eq!(export(&store, ExportScope::WHOLE, page).await, whole);
            }
            let versions: Vec<(&str, u32)> = whole
                .procedures
                .iter()
                .map(|p| (p.definition.name.as_str(), p.version))
                .collect();
            assert_eq!(versions, [("chore", 1), ("pr", 1), ("pr", 2), ("pr", 3)]);
            let without = ExportScope {
                project: None,
                procedures: false,
            };
            let bare = export(&store, without, 1000).await;
            assert_eq!(bare.procedures, []);
            assert_eq!(bare.tasks, whole.tasks);

            let file = file(&whole);
            let Some((server, copy)) = empty(storage).await else {
                return;
            };
            let request = at(ORCH);
            let written = copy.import(&request, &file, &response).await.unwrap();
            let four = |w: &_| matches!(w, Written::Fresh(Imported { procedures: 4, .. }));
            assert!(four(&written));
            let again = copy.import(&request, &file, &response).await.unwrap();
            assert!(matches!(again, Written::Replayed(_)), "the same request");
            let got = export(&copy, ExportScope::WHOLE, 1000).await;
            assert_eq!(got.procedures, whole.procedures);

            // Nobody can hold these again, so each is closed; every other task is as it was.
            let (_, middle, inner) = &runs.nested;
            let closed = [&runs.reset.1, middle, inner, &runs.done.1];
            let waited = store.task(&runs.waiting).await.unwrap();
            let waited = audit_of(&whole.tasks, &waited);
            let closed: BTreeSet<&TaskId> = closed.into_iter().chain([&waited]).collect();
            let expected: Vec<Task> = file
                .tasks
                .iter()
                .map(|(_, task)| {
                    let mut parts = task.clone().into_parts();
                    if closed.contains(&task.id) {
                        parts.state = TaskState::Closed(muster_core::Closure {
                            outcome: Outcome::Superseded,
                            report: None,
                        });
                    }
                    if task.id == *middle {
                        let run = parts.procedure.as_mut().unwrap();
                        run.ended = Some(RunEnd::Abandoned);
                        run.awaits = None;
                    }
                    Task::new(parts).unwrap()
                })
                .collect();
            assert_eq!(timeless(&got.tasks), timeless(&expected));

            let mem = mem();
            assert!(four(&bring(&mem, &file).await.unwrap()));
            let in_mem = export(&mem, ExportScope::WHOLE, 2).await;
            assert_eq!(in_mem.procedures, got.procedures);
            assert_eq!(timeless(&in_mem.tasks), timeless(&got.tasks));
            for task in &got.tasks {
                let events = events(&server, &task.id).await;
                assert!(events.iter().all(|e| e["after"]["imported"] == true));
                assert!(events.iter().all(|e| e["task_rev"] == task.rev.get()));
                let mut expected = vec!["created"];
                assert_eq!(events[0]["after"]["status"], json!(task.status()));
                if let Some(run) = &task.procedure {
                    let after = &events[expected.len()]["after"];
                    let stands = json!({"step": run.step, "round": run.round, "ended": run.ended,
                                        "imported": true});
                    assert_eq!(*after, stands, "{}", task.id);
                    expected.push("procedure_started");
                }
                if !task.decisions.is_empty() {
                    let after = &events[expected.len()]["after"];
                    let held = json!([{"n": 1, "answered": true}, {"n": 2, "answered": false}]);
                    assert_eq!(after["decisions"], held);
                    expected.push("decision_raised");
                }
                // A run's end keeps its report as a note, which comes across as any note does.
                let notes = got.notes.iter().filter(|n| n.task == task.id);
                expected.extend(notes.map(|_| "note_added"));
                assert_eq!(verbs(&events), expected, "{}", task.id);
                let mem = mem.events(&task.id).await.unwrap();
                let mem: Vec<_> = mem.iter().map(|e| (e.verb.as_str(), &e.after)).collect();
                let real: Vec<_> = events
                    .iter()
                    .map(|e| (e["verb"].as_str().unwrap(), Some(e["after"].clone())))
                    .collect();
                let real: Vec<_> = real.iter().map(|(verb, after)| (*verb, after)).collect();
                assert_eq!(mem, real, "{}", task.id);
            }
            goes_on(&copy, &runs).await;
        });
    }
}

/// The spawned task that serves `task`'s run.
fn audit_of(tasks: &[Task], task: &Task) -> TaskId {
    let serves = |t: &&Task| t.serves.as_ref().is_some_and(|s| s.task == task.id);
    tasks.iter().find(serves).unwrap().id.clone()
}

/// A migrated server with nothing in it.
async fn empty(storage: Storage) -> Option<(ScratchServer, SurrealStore)> {
    let server = ScratchServer::start_or_skip(storage).await?;
    let admin = muster_store::Connection::open(&as_user(&server, server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = muster_store::migrate::migrate(&admin).await.unwrap();
    let store = client(&server).await;
    Some((server, store))
}

/// The imported runs are runs: no void round is ready, an audit is taken and its verdict moves
/// its run, its author still can't, and the answer of an imported question passes its step.
async fn goes_on(store: &SurrealStore, runs: &Runs) {
    let query = ReadyQuery {
        project: None,
        labels: BTreeSet::new(),
        limit: NonZeroU32::new(100).unwrap(),
    };
    let ready = store.ready(&query, t0()).await.unwrap();
    let ready: BTreeSet<&TaskId> = ready.iter().map(|task| &task.id).collect();
    let expected = [
        &runs.working,
        &runs.audited.1,
        &runs.auditing.1,
        &runs.detached,
        &runs.breached,
        &runs.restarted,
        &runs.asked,
    ];
    assert_eq!(ready, expected.into_iter().collect());

    let (task, audit) = &runs.auditing;
    let author = store.claim(&at(WORKER), by_id(audit), &response).await;
    assert!(author.is_err(), "{author:?}");
    let held = claim(store, SECOND, audit).await;
    let pass = with(passing(task, "audit", &sha(1)), token(&held));
    let moved = send(store, &at(SECOND), pass).await.unwrap();
    assert_eq!(run_of(&moved).step, "merge");

    let answer = muster_store::DecisionAnswer {
        number: 2,
        answer: "yes".to_owned(),
        send_back: false,
        launcher: None,
    };
    let _ = store
        .answer_decision(&at(PERSON), &runs.waiting, &answer, &response)
        .await
        .unwrap();
    let waited = store.task(&runs.waiting).await.unwrap();
    assert_eq!(run_of(&waited).step, "merge");
    // The next version's number follows the imported ones.
    define(store, &pr()).await;
    let uwb = "uwb".parse().unwrap();
    let latest = store.get_procedure(&uwb, "pr", None).await.unwrap();
    assert_eq!(latest.version, 4);
}

/// Three projects around `uwb`, with an edge of every kind each way across it, one within it and
/// one that doesn't touch it, and two notes on a task of each.
async fn neighbours(store: &SurrealStore) {
    for key in ["aaa", "zzz"] {
        let name = ProjectName::new(key).unwrap();
        let key: ProjectKey = key.parse().unwrap();
        let _ = store
            .create_project(&at(ORCH), key.clone(), name, &response)
            .await
            .unwrap();
        for n in 0..3 {
            let mut new = new_task(&format!("{key} {n}"));
            new.project = key.clone();
            let _ = store.create_task(&at(ORCH), new, &response).await.unwrap();
        }
    }
    for kind in [
        LinkKind::Blocks,
        LinkKind::ParentOf,
        LinkKind::RelatesTo,
        LinkKind::Duplicates,
    ] {
        for (from, to) in [
            ("aaa-1", "uwb-1"),
            ("aaa-1", "zzz-1"),
            ("uwb-2", "zzz-2"),
            ("uwb-2", "uwb-3"),
            ("zzz-3", "uwb-2"),
            ("zzz-3", "aaa-3"),
        ] {
            let link = Link::new(kind, from.parse().unwrap(), to.parse().unwrap()).unwrap();
            let _ = store.link(&at(ORCH), link, &response).await.unwrap();
        }
    }
    for task in ["aaa-3", "uwb-1", "uwb-3", "zzz-1"] {
        let task = task.parse().unwrap();
        for body in ["first", "second"] {
            let _ = store
                .add_note(
                    &at(ORCH),
                    &task,
                    NoteKind::Finding,
                    body.into(),
                    None,
                    &response,
                )
                .await
                .unwrap();
        }
    }
}

/// `whole` narrowed to `project`, as a per-project export narrows it.
fn narrowed(whole: &ExportSnapshot, project: &str) -> ExportSnapshot {
    let project: ProjectKey = project.parse().unwrap();
    let mut some = whole.clone();
    some.projects.retain(|p| p.key == project);
    some.procedures.retain(|p| p.project == project);
    some.tasks.retain(|t| t.id.project == project);
    some.links
        .retain(|l| l.from().project == project || l.to().project == project);
    some.notes.retain(|n| n.task.project == project);
    some
}

/// One project's export is the whole one narrowed to it, at every page size, and its import
/// beside the others' files brings every link back once.
#[test]
fn one_projects_export_is_its_share_of_the_whole() {
    run(|| async {
        let Some((server, store)) = setup_on(Storage::Memory).await else {
            return;
        };
        let _ = every_kind_of_run(&store).await;
        neighbours(&store).await;
        let whole = export(&store, ExportScope::WHOLE, 1000).await;
        assert_eq!(whole.links.len(), 24);
        let copy = mem();
        let mut links = 0;
        for (project, touching) in [("aaa", 12), ("uwb", 16), ("zzz", 16)] {
            let share = narrowed(&whole, project);
            assert_eq!(share.links.len(), touching);
            for page in PAGES {
                let got = export(&store, only(project), page).await;
                assert_eq!(got, share, "{project}, page {page}");
            }
            // Its text cuts its pages too, whatever lies past its end.
            let small = NonZeroU64::new(20).unwrap();
            let page = NonZeroU32::new(1000).unwrap();
            let cut = store.export_scoped(only(project), page, small).collect();
            assert_eq!(cut.await.unwrap(), share, "{project}, cut by text");
            let Written::Fresh(imported) = bring(&copy, &file(&share)).await.unwrap() else {
                panic!("replayed");
            };
            links += imported.links;
        }
        assert_eq!(links, 24, "each crossing link is added by the second file");
        let copied = export(&copy, ExportScope::WHOLE, 1000).await;
        assert_eq!(copied.links, whole.links);
        assert_eq!(copied.procedures, whole.procedures);
        for page in PAGES {
            let got = export(&copy, only("uwb"), page).await;
            assert_eq!(got, narrowed(&copied, "uwb"), "MemStore, page {page}");
        }

        for store in [&store as &dyn AnyExport, &copy] {
            let missing = store.of(only("gone")).await.unwrap_err();
            assert!(
                matches!(&missing, StoreError::NotFound(Missing::Project(key)) if key.as_str() == "gone"),
                "{missing:?}"
            );
            assert_eq!(missing.exit_code(), ExitCode::NotFound);
        }

        // A bad record of another project is no part of this one's export.
        server
            .sql(
                "UPDATE task:['zzz', 1] SET claim_epoch = 5; \
                  CREATE procedure:['zzz', 'bad', 1] SET project = project:zzz, name = 'bad', \
                  version = 1, definition = { step: 5 }, defined_by = 'mac:x', \
                  defined_at = time::now();",
            )
            .await
            .unwrap();
        export(&store, only("uwb"), 1000).await;
        // An export never drops one silently.
        for scope in [only("zzz"), ExportScope::WHOLE] {
            let failed = store.of(scope).await.unwrap_err();
            assert_eq!(failed.exit_code(), ExitCode::Unreachable, "{failed:?}");
        }
        let without = ExportScope {
            procedures: false,
            ..only("zzz")
        };
        assert!(store.of(without).await.is_ok());
    });
}

/// An export whose failure is looked at, of either store.
trait AnyExport {
    fn of(
        &self,
        scope: ExportScope,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<ExportSnapshot, StoreError>> + '_>>;
}

impl<S: Store> AnyExport for S {
    fn of(
        &self,
        scope: ExportScope,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<ExportSnapshot, StoreError>> + '_>> {
        let pages = self.export_scoped(scope, NonZeroU32::MIN, NonZeroU64::MAX);
        Box::pin(pages.collect())
    }
}

/// A definition the database holds already is left as it is if the file has the same, and
/// refuses the file if it differs; and a file without definitions, as an older CLI writes it,
/// comes in where they are held.
#[test]
fn a_definition_the_database_holds_is_skipped_or_refuses_the_file() {
    run(|| async {
        let Some((_source, store)) = setup_on(Storage::Memory).await else {
            return;
        };
        let task = following(&store, "a run").await;
        let whole = export(&store, ExportScope::WHOLE, 1000).await;
        let mut old = file(&whole);
        old.procedures.clear();
        let definition = serde_json::to_string(&whole.procedures[0].definition).unwrap();
        let Some((server, copy)) = empty(Storage::Memory).await else {
            return;
        };
        let refused = bring(&copy, &old).await.unwrap_err();
        assert_eq!(refused.exit_code(), ExitCode::BadInput);
        let why = refused.to_string();
        assert!(
            why.contains("line 3: ")
                && why.contains(&task.to_string())
                && why.contains("version 1"),
            "{why}"
        );
        assert_eq!(copy.projects().await.unwrap(), []);

        // Only a database that lost a project holds a definition without one.
        let hold = |version: u32, description: &str| {
            format!(
                "CREATE procedure:['uwb', 'pr', {version}] SET project = project:uwb, \
                 name = 'pr', version = {version}, defined_by = 'mac:first', \
                 defined_at = d'2026-12-01T00:00:00Z', \
                 definition = object::extend({definition}, {{ description: '{description}' }});"
            )
        };
        server.sql(&hold(1, "other")).await.unwrap();
        let refused = bring(&copy, &file(&whole)).await.unwrap_err();
        let why = refused.to_string();
        assert!(
            why.contains("line 2: ") && why.contains("another definition"),
            "{why}"
        );
        assert_eq!(refused.exit_code(), ExitCode::BadInput);
        assert_eq!(copy.projects().await.unwrap(), []);

        for old_cli in [false, true] {
            let Some((server, copy)) = empty(Storage::Memory).await else {
                return;
            };
            server.sql(&hold(1, "")).await.unwrap();
            let source = if old_cli { &old } else { &file(&whole) };
            let _ = bring(&copy, source).await.unwrap();
            let kept = export(&copy, ExportScope::WHOLE, 1000).await.procedures;
            assert_eq!(kept.len(), 1);
            assert_eq!(kept[0].definition, whole.procedures[0].definition);
            assert_eq!(kept[0].defined_by, agent("mac:first"), "left as it was");
            assert_eq!(run_of(&copy.task(&task).await.unwrap()).step, "build");
        }
    });
}

/// A void audit that someone holds is imported closed whatever its status, and a live one open:
/// see [`an_import_brings_back_every_definition_run_and_decision`]. One already closed keeps how
/// it was closed.
#[test]
fn a_closed_void_task_keeps_its_outcome() {
    run(|| async {
        let Some((_source, store)) = setup_on(Storage::Memory).await else {
            return;
        };
        let (task, _, audit) = at_audit(&store, "reset").await;
        let held = claim(&store, AUDITOR, &audit).await;
        let _ = send(&store, &at(ORCH), new_head(&task, &sha(2)))
            .await
            .unwrap();
        let mut done = close(&audit, Outcome::Done, token(&held));
        done.report = Some("found two bugs".to_owned());
        let _ = store.close(&at(AUDITOR), done, &response).await.unwrap();
        let copy = mem();
        let whole = export(&store, ExportScope::WHOLE, 1000).await;
        let _ = bring(&copy, &file(&whole)).await.unwrap();
        let audit = copy.task(&audit).await.unwrap();
        assert_eq!(audit.status(), Status::Closed);
        let closure = audit.state().closure().unwrap();
        assert_eq!(closure.outcome, Outcome::Done);
        assert_eq!(closure.report.as_deref(), Some("found two bugs"));
    });
}
