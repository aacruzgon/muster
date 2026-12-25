//! What S6's server tests share: a throwaway server migrated as `muster_admin`, stores on it
//! as `musterd`, and requests for the store's keyed writes. Root's `ScratchServer::sql` seeds
//! what no store method writes yet.

use core::sync::atomic::{AtomicU32, Ordering};

use jiff::Timestamp;
use muster_core::IdempotencyKey;
use muster_store::migrate;
use muster_store::{
    ConnectOptions, Connection, Credentials, Password, RequestHash, StoredResponse, SurrealStore,
    WriteContext, Written,
};
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};

/// Options for `server` as `login`.
pub(crate) fn as_user(server: &ScratchServer, login: &Login) -> ConnectOptions {
    muster_testkit::surreal::patient(ConnectOptions::new(
        format!("ws://{}", server.address()),
        NAMESPACE,
        DATABASE,
        Credentials::Database {
            username: login.username.clone(),
            password: Password::new(login.password.clone()),
        },
    ))
}

/// A store on `server`, on a connection of its own, signed in as `musterd`.
pub(crate) async fn store_on(server: &ScratchServer) -> SurrealStore {
    SurrealStore::open(as_user(server, server.musterd().unwrap()))
        .await
        .unwrap()
}

/// A server on `storage`, migrated, and a store on it; `None` to skip, when there is no
/// `surreal` binary and it isn't required.
pub(crate) async fn setup_on(storage: Storage) -> Option<(ScratchServer, SurrealStore)> {
    let server = ScratchServer::start_or_skip(storage).await?;
    let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    let store = store_on(&server).await;
    Some((server, store))
}

/// [`setup_on`] `surrealkv:`, production's engine.
pub(crate) async fn setup() -> Option<(ScratchServer, SurrealStore)> {
    setup_on(Storage::SurrealKv).await
}

/// A request at `now`, from `mac:w-build-3`, with a key no other request in the process uses.
pub(crate) fn ctx_at(now: Timestamp) -> WriteContext {
    static KEYS: AtomicU32 = AtomicU32::new(0);
    let n = KEYS.fetch_add(1, Ordering::Relaxed);
    WriteContext {
        agent: "mac:w-build-3".parse().unwrap(),
        idempotency: IdempotencyKey::new(format!("s6-{n}")).unwrap(),
        request_hash: RequestHash([6; 32]),
        now,
    }
}

/// [`ctx_at`] now.
pub(crate) fn ctx() -> WriteContext {
    ctx_at(Timestamp::now())
}

/// The response a write stores with its record.
pub(crate) fn response<T>(_: &T) -> StoredResponse {
    StoredResponse {
        status: 201,
        content_type: "application/json".to_owned(),
        body: b"{}".to_vec(),
    }
}

/// The value of a write that ran now.
pub(crate) fn fresh<T: core::fmt::Debug>(written: Written<T>) -> T {
    match written {
        Written::Fresh(value) => value,
        Written::Replayed(r) => panic!("replayed, not written: {r:?}"),
    }
}
