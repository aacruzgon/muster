//! `musterd admin archive-events`, over the admin socket and `--direct` (roadmap B3;
//! docs/backup-and-recovery.md, "Event retention").

use std::fs;
use std::num::NonZeroU32;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    Credential, EditGuard, EventId, ExitCode, HistoryEntry, IdempotencyKey, Outcome, TaskId,
};
use muster_store::{
    CloseRequest, EVENT_RETENTION, RequestHash, Store, StoredResponse, TaskPatch, WriteContext,
};
use muster_testkit::mem::{MemClock, MemStore};
use serde_json::{Value, json};

use super::{Rig, migrated, new_task, project, store, task};
use crate::admin::error::AdminError;
use crate::admin::socket::SocketError;
use crate::admin::{Admin, ArchiveEventsCommand};
use crate::auth::MachineTokens;
use crate::{AppState, ClockState};

fn rsp<T>(_: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "application/json".to_owned(),
        body: Vec::new(),
    }
}

fn ctx(seq: u32, now: Timestamp) -> WriteContext {
    WriteContext {
        agent: "mac:orch".parse().unwrap(),
        idempotency: IdempotencyKey::new(format!("admin-arch-{seq}")).unwrap(),
        request_hash: RequestHash([u8::try_from(seq % 251).unwrap(); 32]),
        now,
    }
}

/// A task created at `first_at` and closed at `second_at`: the close records its status, so
/// the creation can be archived once it is old.
async fn seed_two_revisions(
    store: &impl Store,
    key_str: &str,
    first_at: Timestamp,
    second_at: Timestamp,
    seq: &mut u32,
) -> TaskId {
    let p = project(store, key_str).await;
    *seq += 1;
    let t = match store
        .create_task(&ctx(*seq, first_at), new_task(&p, "old task"), &rsp)
        .await
        .unwrap()
    {
        muster_store::Written::Fresh(t) => t.id,
        muster_store::Written::Replayed(_) => panic!("replayed"),
    };
    *seq += 1;
    let _ = store
        .close(
            &ctx(*seq, second_at),
            CloseRequest {
                task: t.clone(),
                credential: Credential::Force,
                outcome: Outcome::Wontfix,
                duplicate_of: None,
                report: None,
            },
            &rsp,
        )
        .await
        .unwrap();
    t
}

#[tokio::test(flavor = "multi_thread")]
async fn over_the_socket_uses_musterds_clock_writes_mode_600_jsonl_and_deletes_idempotently() {
    let rig = Rig::new("127.0.0.1:1");
    let fixed_now: Timestamp = "2026-12-09T02:00:00Z".parse().unwrap();
    let expected_cutoff = fixed_now.checked_sub(EVENT_RETENTION).unwrap();
    let clock = MemClock::new(fixed_now);
    let store = Arc::new(MemStore::new(clock));

    let mut seq = 0;
    let t1 = seed_two_revisions(
        store.as_ref(),
        "uwb",
        expected_cutoff
            .checked_sub(SignedDuration::from_millis(1))
            .unwrap(),
        expected_cutoff
            .checked_add(SignedDuration::from_millis(1))
            .unwrap(),
        &mut seq,
    )
    .await;
    // Also a task with only one very old event (never archived).
    let t2 = {
        seq += 1;
        match store
            .create_task(
                &ctx(
                    seq,
                    fixed_now
                        .checked_sub(SignedDuration::from_hours(400 * 24))
                        .unwrap(),
                ),
                new_task(&"uwb".parse().unwrap(), "single old"),
                &rsp,
            )
            .await
            .unwrap()
        {
            muster_store::Written::Fresh(t) => t.id,
            muster_store::Written::Replayed(_) => panic!("replayed"),
        }
    };

    let state =
        AppState::new(Arc::clone(&store), rig.loaded()).with_clock(Arc::new(move || fixed_now));
    let served = rig
        .serve(state.clone(), Arc::new(MachineTokens::default()))
        .await;

    // 1. Select writes mode 0600 JSONL and returns summary with musterd's cut-off.
    let out_jsonl = rig.dir.path().join("selected.jsonl");
    let select_out = rig
        .run(Admin::ArchiveEvents(ArchiveEventsCommand::Select {
            out: out_jsonl.clone(),
            limit: NonZeroU32::new(1000).unwrap(),
            from: None,
            direct: false,
        }))
        .await
        .ok();
    let summary: Value = serde_json::from_str(select_out.trim()).unwrap();
    assert_eq!(summary["cutoff"], expected_cutoff.to_string());
    assert_eq!(summary["count"], 1);
    assert_eq!(summary["has_more"], false);
    assert_eq!(
        fs::metadata(&out_jsonl).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let lines: Vec<HistoryEntry> = fs::read_to_string(&out_jsonl)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].task.as_ref().unwrap().id, t1);
    assert_eq!(lines[0].task.as_ref().unwrap().position.task_rev.get(), 1);

    let ids_file = rig.dir.path().join("ids.json");
    let ids: Vec<&str> = lines.iter().map(|e| e.id.as_str()).collect();
    fs::write(&ids_file, serde_json::to_string(&ids).unwrap()).unwrap();

    // 2. Clock guard refuses both select and delete while clock is behind the feed.
    assert_clock_guard_refuses(&rig, &state, &out_jsonl, &ids_file).await;
    assert_eq!(store.events(&t1).await.unwrap().len(), 2);

    // 3. Once the clock is in step, a delete naming an event the retention keeps (t1's
    //    newest, 1 ms inside it) is refused whole, as bad input.
    state.vitals().set_clock(ClockState::InStep);
    refuses_a_retained_id(&rig, store.as_ref(), &t1, &lines[0].id).await;

    // 4. The archived ids are deleted, and a repeat deletes nothing more.
    let del_out = rig
        .run(Admin::ArchiveEvents(ArchiveEventsCommand::Delete {
            ids_file: ids_file.clone(),
            direct: false,
        }))
        .await
        .ok();
    assert_eq!(
        serde_json::from_str::<Value>(del_out.trim()).unwrap()["deleted"],
        1
    );

    let del_again = rig
        .run(Admin::ArchiveEvents(ArchiveEventsCommand::Delete {
            ids_file,
            direct: false,
        }))
        .await
        .ok();
    assert_eq!(
        serde_json::from_str::<Value>(del_again.trim()).unwrap()["deleted"],
        0
    );

    // Both tasks keep their newest event.
    assert_eq!(store.events(&t1).await.unwrap().len(), 1);
    assert_eq!(store.events(&t2).await.unwrap().len(), 1);

    served.stop().await;
}

/// A delete naming `t1`'s newest event, beside `archived`, is refused whole, as bad input.
async fn refuses_a_retained_id(rig: &Rig, store: &MemStore, t1: &TaskId, archived: &EventId) {
    let kept = store.events(t1).await.unwrap()[1].id.clone();
    let mixed = rig.dir.path().join("mixed.json");
    fs::write(&mixed, serde_json::to_vec(&[archived, &kept]).unwrap()).unwrap();
    let err = rig
        .run(Admin::ArchiveEvents(ArchiveEventsCommand::Delete {
            ids_file: mixed,
            direct: false,
        }))
        .await
        .err();
    assert_eq!(err.exit_code(), ExitCode::BadInput, "{err}");
    assert!(format!("{err:?}").contains(kept.as_str()), "{err:?}");
    assert_eq!(store.events(t1).await.unwrap().len(), 2);
}

async fn assert_clock_guard_refuses(
    rig: &Rig,
    state: &AppState<MemStore>,
    out_jsonl: &std::path::Path,
    ids_file: &std::path::Path,
) {
    state.vitals().set_clock(ClockState::BehindFeed);
    let err = rig
        .run(Admin::ArchiveEvents(ArchiveEventsCommand::Select {
            out: out_jsonl.to_owned(),
            limit: NonZeroU32::new(1000).unwrap(),
            from: None,
            direct: false,
        }))
        .await
        .err();
    assert_eq!(err.exit_code(), ExitCode::Busy);
    let err = rig
        .run(Admin::ArchiveEvents(ArchiveEventsCommand::Delete {
            ids_file: ids_file.to_owned(),
            direct: false,
        }))
        .await
        .err();
    assert_eq!(err.exit_code(), ExitCode::Busy);
}

#[tokio::test(flavor = "multi_thread")]
async fn over_the_socket_chunks_large_delete_id_lists() {
    let rig = Rig::new("127.0.0.1:1");
    let fixed_now: Timestamp = "2026-12-09T02:00:00Z".parse().unwrap();
    let old = fixed_now
        .checked_sub(SignedDuration::from_hours(400 * 24))
        .unwrap();
    let store = Arc::new(MemStore::new(MemClock::new(fixed_now)));

    let p = project(store.as_ref(), "uwb").await;
    let mut seq = 0_u32;
    seq += 1;
    let tid = match store
        .create_task(&ctx(seq, old), new_task(&p, "many edits"), &rsp)
        .await
        .unwrap()
    {
        muster_store::Written::Fresh(t) => t.id,
        muster_store::Written::Replayed(_) => panic!("replayed"),
    };
    // 251 edits, so 250 archivable events (> 4096 bytes of JSON ids): the socket delete must
    // chunk across requests.
    for i in 0..251 {
        seq += 1;
        let _ = store
            .edit_task(
                &ctx(
                    seq,
                    old.checked_add(SignedDuration::from_secs(i64::from(i) + 1))
                        .unwrap(),
                ),
                &tid,
                TaskPatch {
                    body: Some(format!("edit {i}")),
                    ..TaskPatch::default()
                },
                EditGuard::RespectClaim,
                &rsp,
            )
            .await
            .unwrap();
    }

    let state =
        AppState::new(Arc::clone(&store), rig.loaded()).with_clock(Arc::new(move || fixed_now));
    let served = rig.serve(state, Arc::new(MachineTokens::default())).await;

    let out_jsonl = rig.dir.path().join("many.jsonl");
    let select_out = rig
        .run(Admin::ArchiveEvents(ArchiveEventsCommand::Select {
            out: out_jsonl.clone(),
            limit: NonZeroU32::new(500).unwrap(),
            from: None,
            direct: false,
        }))
        .await
        .ok();
    let summary: Value = serde_json::from_str(select_out.trim()).unwrap();
    assert_eq!(summary["count"], 250);
    assert_eq!(summary["has_more"], false);

    let ids: Vec<EventId> = fs::read_to_string(&out_jsonl)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<HistoryEntry>(l).unwrap().id)
        .collect();
    let ids_file = rig.dir.path().join("many_ids.json");
    fs::write(&ids_file, serde_json::to_vec(&ids).unwrap()).unwrap();

    let del_out = rig
        .run(Admin::ArchiveEvents(ArchiveEventsCommand::Delete {
            ids_file,
            direct: false,
        }))
        .await
        .ok();
    let del_summary: Value = serde_json::from_str(del_out.trim()).unwrap();
    assert_eq!(del_summary["deleted"], 250);
    // The creation, the one record of its status, and the newest edit stay.
    assert_eq!(store.events(&tid).await.unwrap().len(), 2);

    served.stop().await;
}

/// The summary of a batch that isn't the last names the task the next one starts from, and
/// `--from` that task answers the rest. The last one's names none.
#[tokio::test(flavor = "multi_thread")]
async fn a_selection_goes_on_from_the_task_its_summary_names() {
    let rig = Rig::new("127.0.0.1:1");
    let fixed_now: Timestamp = "2026-12-09T02:00:00Z".parse().unwrap();
    let days_ago = |days: i64| {
        fixed_now
            .checked_sub(SignedDuration::from_hours(days * 24))
            .unwrap()
    };
    let store = Arc::new(MemStore::new(MemClock::new(fixed_now)));
    let mut seq = 0;
    // The first task's event is the younger: a selection goes by task, not by age.
    let first = seed_two_revisions(&*store, "uwb", days_ago(400), days_ago(390), &mut seq).await;
    let second = seed_two_revisions(&*store, "uwc", days_ago(500), days_ago(490), &mut seq).await;
    let state =
        AppState::new(Arc::clone(&store), rig.loaded()).with_clock(Arc::new(move || fixed_now));
    let served = rig.serve(state, Arc::new(MachineTokens::default())).await;

    let out_jsonl = rig.dir.path().join("selected.jsonl");
    let select = async |from: Option<TaskId>| {
        let out = rig
            .run(Admin::ArchiveEvents(ArchiveEventsCommand::Select {
                out: out_jsonl.clone(),
                limit: NonZeroU32::new(1).unwrap(),
                from,
                direct: false,
            }))
            .await
            .ok();
        let event = fs::read_to_string(&out_jsonl).unwrap();
        let event: HistoryEntry = serde_json::from_str(event.trim()).unwrap();
        let summary: Value = serde_json::from_str(out.trim()).unwrap();
        (event.task.unwrap().id, summary)
    };
    let (task, summary) = select(None).await;
    assert_eq!((&task, &summary["has_more"]), (&first, &json!(true)));
    assert_eq!(summary["next"], second.to_string());
    let next: TaskId = summary["next"].as_str().unwrap().parse().unwrap();
    let (task, summary) = select(Some(next)).await;
    assert_eq!((&task, &summary["has_more"]), (&second, &json!(false)));
    assert_eq!(summary.get("next"), None);

    served.stop().await;
}

/// A marker left committed, and a clock of `musterd`'s ahead of SurrealDB's, end the delete
/// in exit 9, over the socket and `--direct`: a person has to look.
#[tokio::test(flavor = "multi_thread")]
async fn a_left_marker_or_a_clock_ahead_is_exit_9() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let s = Arc::new(store(&rig, &server).await);
    let old = Timestamp::now()
        .checked_sub(SignedDuration::from_hours(400 * 24))
        .unwrap();
    let mut seq = 0;
    let tid = seed_two_revisions(s.as_ref(), "uwb", old, old, &mut seq).await;
    let ids_file = rig.dir.path().join("ids.json");
    let creation = s.events(&tid).await.unwrap()[0].id.clone();
    fs::write(&ids_file, serde_json::to_vec(&[creation]).unwrap()).unwrap();
    let delete = |direct| {
        Admin::ArchiveEvents(ArchiveEventsCommand::Delete {
            ids_file: ids_file.clone(),
            direct,
        })
    };
    let needs_a_person = |err: AdminError, says: &str| {
        assert_eq!(err.exit_code(), ExitCode::Internal, "{err}");
        assert!(err.to_string().contains(says), "{err}");
    };

    server
        .sql("CREATE event_archive:run SET cutoff = time::now() - 400d")
        .await
        .unwrap();
    needs_a_person(rig.run(delete(true)).await.err(), "archive marker");

    let ahead = Arc::new(|| {
        Timestamp::now()
            .checked_add(SignedDuration::from_hours(1))
            .unwrap()
    });
    let state = AppState::new(Arc::clone(&s), rig.loaded()).with_clock(ahead);
    let running = rig.serve(state, Arc::new(MachineTokens::default())).await;
    needs_a_person(rig.run(delete(false)).await.err(), "archive marker");
    server.sql("DELETE event_archive:run").await.unwrap();
    needs_a_person(rig.run(delete(false)).await.err(), "clock");
    assert_eq!(s.events(&tid).await.unwrap().len(), 2);

    running.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn direct_select_and_delete_work_when_stopped_and_refuse_while_running() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let s = store(&rig, &server).await;
    let old = Timestamp::now()
        .checked_sub(SignedDuration::from_hours(400 * 24))
        .unwrap();
    let recent = Timestamp::now()
        .checked_sub(SignedDuration::from_hours(10 * 24))
        .unwrap();
    let mut seq = 0;
    let tid = seed_two_revisions(&s, "uwb", old, recent, &mut seq).await;
    // Also a task whose single event is recent.
    let _recent_task = task(&s, new_task(&"uwb".parse().unwrap(), "recent")).await;

    let out_jsonl = rig.dir.path().join("direct.jsonl");

    // `--direct` selects and deletes the one old event that isn't its task's newest.
    let select_out = rig
        .run(Admin::ArchiveEvents(ArchiveEventsCommand::Select {
            out: out_jsonl.clone(),
            limit: NonZeroU32::new(1000).unwrap(),
            from: None,
            direct: true,
        }))
        .await
        .ok();
    let summary: Value = serde_json::from_str(select_out.trim()).unwrap();
    assert_eq!(summary["count"], 1);

    let entry: HistoryEntry =
        serde_json::from_str(fs::read_to_string(&out_jsonl).unwrap().trim()).unwrap();
    let ids_file = rig.dir.path().join("direct_ids.json");
    fs::write(
        &ids_file,
        serde_json::to_string(&[entry.id.as_str()]).unwrap(),
    )
    .unwrap();

    let del_out = rig
        .run(Admin::ArchiveEvents(ArchiveEventsCommand::Delete {
            ids_file: ids_file.clone(),
            direct: true,
        }))
        .await
        .ok();
    let del_summary: Value = serde_json::from_str(del_out.trim()).unwrap();
    assert_eq!(del_summary["deleted"], 1);
    assert_eq!(s.events(&tid).await.unwrap().len(), 1);

    // Refused while `musterd` holds its admin socket lock: last, so nothing after it depends
    // on the lock being let go.
    let _lock = rig.hold_socket_lock();
    for command in [
        ArchiveEventsCommand::Select {
            out: out_jsonl,
            limit: NonZeroU32::new(1000).unwrap(),
            from: None,
            direct: true,
        },
        ArchiveEventsCommand::Delete {
            ids_file,
            direct: true,
        },
    ] {
        let err = rig.run(Admin::ArchiveEvents(command)).await.err();
        assert!(
            matches!(&err, AdminError::Socket(SocketError::LockHeld(path)) if *path == rig.socket()),
            "{err}"
        );
        assert_eq!(err.exit_code(), ExitCode::BadInput);
    }
}

/// One event longer than the reply's batch budget still crosses the socket, on its own.
#[tokio::test(flavor = "multi_thread")]
async fn over_the_socket_a_large_event_goes_alone() {
    const BODY: usize = 17 << 20;
    let rig = Rig::new("127.0.0.1:1");
    let fixed_now: Timestamp = "2026-12-09T02:00:00Z".parse().unwrap();
    let old = fixed_now
        .checked_sub(SignedDuration::from_hours(400 * 24))
        .unwrap();
    let store = Arc::new(MemStore::new(MemClock::new(fixed_now)));

    let p = project(store.as_ref(), "uwb").await;
    let tid = match store
        .create_task(&ctx(1, old), new_task(&p, "one large edit"), &rsp)
        .await
        .unwrap()
    {
        muster_store::Written::Fresh(t) => t.id,
        muster_store::Written::Replayed(_) => panic!("replayed"),
    };
    let patch = TaskPatch {
        body: Some("x".repeat(BODY)),
        ..TaskPatch::default()
    };
    let _ = store
        .edit_task(&ctx(2, old), &tid, patch, EditGuard::RespectClaim, &rsp)
        .await
        .unwrap();
    let close = CloseRequest {
        task: tid,
        credential: Credential::Force,
        outcome: Outcome::Wontfix,
        duplicate_of: None,
        report: None,
    };
    let _ = store.close(&ctx(3, old), close, &rsp).await.unwrap();

    let state =
        AppState::new(Arc::clone(&store), rig.loaded()).with_clock(Arc::new(move || fixed_now));
    let served = rig.serve(state, Arc::new(MachineTokens::default())).await;
    let out_jsonl = rig.dir.path().join("large.jsonl");
    let ids_file = rig.dir.path().join("ids.json");

    // The creation alone, then the edit alone.
    for has_more in [true, false] {
        let select_out = rig
            .run(Admin::ArchiveEvents(ArchiveEventsCommand::Select {
                out: out_jsonl.clone(),
                limit: NonZeroU32::new(1000).unwrap(),
                from: None,
                direct: false,
            }))
            .await
            .ok();
        let summary: Value = serde_json::from_str(select_out.trim()).unwrap();
        assert_eq!(summary["count"], 1);
        assert_eq!(summary["has_more"], has_more);

        let line = fs::read_to_string(&out_jsonl).unwrap();
        let event: HistoryEntry = serde_json::from_str(line.trim_end()).unwrap();
        fs::write(&ids_file, serde_json::to_vec(&[&event.id]).unwrap()).unwrap();
        if !has_more {
            let body = &event.after.as_ref().unwrap()["body"];
            assert_eq!(body.as_str().unwrap().len(), BODY);
        }
        let _ = rig
            .run(Admin::ArchiveEvents(ArchiveEventsCommand::Delete {
                ids_file: ids_file.clone(),
                direct: false,
            }))
            .await
            .ok();
    }

    served.stop().await;
}
