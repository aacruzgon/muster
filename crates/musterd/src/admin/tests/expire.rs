//! `expire-all`, direct and over the socket: it ends live leases too, as expired, with the
//! admin as the event's actor (docs/backup-and-recovery.md, "Restore", step 7).

use std::sync::Arc;

use jiff::Timestamp;
use muster_core::{Actor, ExitCode, Status, SystemActor, TaskId};
use muster_store::{Store, SurrealStore};
use muster_testkit::mem::{MemClock, MemStore};
use muster_testkit::surreal::{Provision, ScratchServer, Storage};
use serde_json::json;

use super::{
    Rig, agent, chain, claim, migrated, new_task, project, rows, server, store, store_options, task,
};
use crate::admin::Admin;
use crate::admin::error::AdminError;
use crate::admin::socket::SocketError;
use crate::auth::MachineTokens;
use crate::{AppState, ClockState};

const DIRECT: Admin = Admin::ExpireAll { direct: true };
const OVER_SOCKET: Admin = Admin::ExpireAll { direct: false };

/// Two claims with an hour's lease on a store, and one task nobody holds.
async fn claimed(store: &impl Store) -> [TaskId; 3] {
    let key = project(store, "uwb").await;
    let ids = [
        task(store, new_task(&key, "one")).await,
        task(store, new_task(&key, "two")).await,
        task(store, new_task(&key, "free")).await,
    ];
    claim(store, "mac:w1", &ids[0]).await;
    claim(store, "debian:w2", &ids[1]).await;
    ids
}

#[tokio::test(flavor = "multi_thread")]
async fn direct_ends_live_leases_as_expired() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let store = store(&rig, &server).await;
    let [one, two, free] = claimed(&store).await;
    // The leases are live: the reaper would end none of them.
    assert_eq!(
        store.expire_leases(Timestamp::now()).await.unwrap(),
        Vec::new()
    );
    let before = store.task(&free).await.unwrap();
    let old_epoch = store.task(&one).await.unwrap().claim().unwrap().epoch;

    let out = rig.run(DIRECT).await.ok();
    assert_eq!(
        out,
        "expired uwb-1, held by mac:w1\nexpired uwb-2, held by debian:w2\nclaims ended: 2\n"
    );
    for (id, holder) in [(&one, "mac:w1"), (&two, "debian:w2")] {
        let task = store.task(id).await.unwrap();
        assert_eq!(task.status(), Status::Open, "{id}");
        assert!(task.claim().is_none(), "{id}");
        let events = store.events(id).await.unwrap();
        let last = events.last().unwrap();
        assert_eq!(
            serde_json::to_value(last.verb).unwrap(),
            json!("expired"),
            "{id}"
        );
        assert_eq!(last.actor, Actor::System(SystemActor::Admin), "{id}");
        let record = format!(
            "SELECT VALUE [last_claim.ended, last_claim.agent, last_claim.epoch] \
             FROM ONLY task:['uwb', {}]",
            id.number
        );
        assert_eq!(
            rows(&server, &record).await,
            json!(["expired", agent(holder).to_string(), old_epoch.get()])
        );
    }
    // The one nobody held wasn't written.
    assert_eq!(store.task(&free).await.unwrap(), before);

    // Running it again finds nothing to end.
    assert_eq!(rig.run(DIRECT).await.ok(), "no task was claimed\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn direct_refuses_while_the_admin_socket_lock_is_held() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let store = store(&rig, &server).await;
    let [one, ..] = claimed(&store).await;
    let _lock = rig.hold_socket_lock();
    let error = rig.run(DIRECT).await.err();
    assert!(
        matches!(error, AdminError::Socket(SocketError::LockHeld(_))),
        "{error}"
    );
    assert_eq!(store.task(&one).await.unwrap().status(), Status::InProgress);
}

#[tokio::test(flavor = "multi_thread")]
async fn direct_refuses_a_database_that_isnt_migrated() {
    let Some(server) = server(Provision::Muster).await else {
        return;
    };
    let rig = Rig::of(&server);
    let error = rig.run(DIRECT).await.err();
    assert_eq!(error.exit_code(), ExitCode::Unreachable);
    let shown = chain(error);
    assert!(shown.contains("schema"), "{shown}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_fails_part_way_prints_the_claims_it_ended() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let store = store(&rig, &server).await;
    let [one, ..] = claimed(&store).await;
    // `uwb-2`, `in_progress` with no claim, breaks an invariant: the run reads it and fails.
    server
        .sql("UPDATE task:['uwb', 2] SET claim = NONE;")
        .await
        .unwrap();
    let printed = "expired uwb-1, held by mac:w1\nclaims ended: 1\n";

    let ran = rig.run(DIRECT).await;
    assert_eq!(ran.out, printed);
    assert_eq!(ran.err().exit_code(), ExitCode::Internal);

    claim(&store, "mac:w1", &one).await;
    let tokens = Arc::new(MachineTokens::default());
    let asked = rig
        .serve(AppState::new(Arc::new(store), rig.loaded()), tokens)
        .await;
    let ran = rig.run(OVER_SOCKET).await;
    assert_eq!(ran.out, printed);
    let error = ran.err();
    assert_eq!(error.exit_code(), ExitCode::Internal);
    asked.stop().await;
}

fn memory() -> (Arc<MemStore>, MemClock) {
    let clock = MemClock::new(Timestamp::now());
    (Arc::new(MemStore::new(clock.clone())), clock)
}

#[tokio::test(flavor = "multi_thread")]
async fn over_the_socket_the_running_musterd_ends_every_claim() {
    let rig = Rig::new("127.0.0.1:1");
    let (store, _clock) = memory();
    let [one, two, _] = claimed(store.as_ref()).await;
    let state = AppState::new(Arc::clone(&store), rig.loaded());
    let served = rig.serve(state, Arc::new(MachineTokens::default())).await;

    let out = rig.run(OVER_SOCKET).await.ok();
    assert_eq!(
        out,
        "expired uwb-1, held by mac:w1\nexpired uwb-2, held by debian:w2\nclaims ended: 2\n"
    );
    for id in [&one, &two] {
        assert_eq!(store.task(id).await.unwrap().status(), Status::Open);
    }
    assert_eq!(rig.run(OVER_SOCKET).await.ok(), "no task was claimed\n");
    served.stop().await;

    // Stopped, there is nobody to ask.
    let error = rig.run(OVER_SOCKET).await.err();
    assert!(
        matches!(error, AdminError::Socket(SocketError::NotRunning { .. })),
        "{error}"
    );
    assert_eq!(error.exit_code(), ExitCode::Unreachable);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_socket_refuses_while_the_clock_is_behind_the_feed() {
    let rig = Rig::new("127.0.0.1:1");
    let (store, _clock) = memory();
    let [one, ..] = claimed(store.as_ref()).await;
    let state = AppState::new(Arc::clone(&store), rig.loaded());
    state.vitals().set_clock(ClockState::BehindFeed);
    let _served = rig
        .serve(state.clone(), Arc::new(MachineTokens::default()))
        .await;

    let error = rig.run(OVER_SOCKET).await.err();
    assert!(
        matches!(&error, AdminError::Refused { code: ExitCode::Busy, message }
            if message.contains("clock")),
        "{error}"
    );
    assert_eq!(store.task(&one).await.unwrap().status(), Status::InProgress);
    // Once the clock has passed the feed, it goes through.
    state.vitals().set_clock(ClockState::InStep);
    assert!(
        rig.run(OVER_SOCKET)
            .await
            .ok()
            .ends_with("claims ended: 2\n")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_store_failure_reaches_the_command_with_its_exit_code() {
    let Some(mut server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
        return;
    };
    let rig = Rig::of(&server);
    rig.run(Admin::Migrate).await.ok();
    // With production's deadline: it is what ends the call on a server that is gone, well
    // within the command's own wait.
    let store = SurrealStore::open(store_options(&rig, &server))
        .await
        .unwrap();
    let state = AppState::new(Arc::new(store), rig.loaded());
    let _served = rig.serve(state, Arc::new(MachineTokens::default())).await;
    server.kill().unwrap();
    let error = rig.run(OVER_SOCKET).await.err();
    assert!(
        matches!(&error, AdminError::Refused { code: ExitCode::Unreachable, message }
            if message.contains("database unavailable")),
        "{error}"
    );
}
