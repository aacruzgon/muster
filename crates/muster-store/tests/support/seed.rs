//! Rows for the read tests, written as root through `ScratchServer::sql`, since the store's
//! writes are other tasks': tasks, edges, notes and events as SurrealQL, built from the
//! `muster-core` values the tests then expect back.
//!
//! `task.created_at` is `VALUE time::now() READONLY`, so the database, not the test, picks it;
//! [`put`] reads it back and returns the task as stored.

use muster_core::{HistoryEntry, HistoryPosition, LinkKind, Note, Task, TaskId};
use muster_store::migrate;
use muster_store::{ConnectOptions, Connection, Credentials, Password, SurrealStore};
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};
use serde_json::Value;

/// The keys of a task's JSON whose strings are datetimes.
const TIMES: [&str; 8] = [
    "at",
    "answered_at",
    "claimed_at",
    "lease_until",
    "since",
    "defer_until",
    "created_at",
    "updated_at",
];

/// `value` as a SurrealQL literal: datetime strings under [`TIMES`] keys as `d"..."`, `null` as
/// `NULL`.
pub(crate) fn surql(value: &Value, key: Option<&str>) -> String {
    match value {
        // `NULL`, not `NONE`: inside an object `NONE` drops the key, so an event's
        // `{"defer_until": null}` would come back as `{}`.
        Value::Null => "NULL".to_owned(),
        Value::String(s) if key.is_some_and(|k| TIMES.contains(&k)) => format!("d\"{s}\""),
        Value::Array(a) => format!(
            "[{}]",
            a.iter()
                .map(|v| surql(v, None))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(o) => format!(
            "{{ {} }}",
            o.iter()
                .map(|(k, v)| format!(
                    "{}: {}",
                    serde_json::to_string(k).unwrap(),
                    surql(v, Some(k))
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        other => other.to_string(),
    }
}

/// The record id of a task: `task:['uwb', 17]`.
pub(crate) fn rid(id: &TaskId) -> String {
    format!("task:['{}', {}]", id.project, id.number)
}

/// Creates the project record, so reads that name it find it.
pub(crate) async fn project(server: &ScratchServer, key: &str) {
    server
        .sql(&format!(
            "CREATE project:{key} SET name = '{key}', next_number = 1000;"
        ))
        .await
        .unwrap();
}

/// Writes `task` as `task:[project, number]`, in its project, and returns it with the
/// `created_at` and `updated_at` the database gave it.
pub(crate) async fn put(server: &ScratchServer, task: &Task) -> Task {
    let mut json = serde_json::to_value(task).unwrap();
    let obj = json.as_object_mut().unwrap();
    obj.remove("id");
    let content = surql(&json, None);
    let content = format!(
        "{{ project: project:{}, {}",
        task.id.project,
        &content["{ ".len()..]
    );
    let res = server
        .sql(&format!(
            "CREATE {rid} CONTENT {content}; SELECT VALUE [created_at, updated_at] FROM ONLY {rid};",
            rid = rid(&task.id)
        ))
        .await
        .unwrap();
    let times = res[1].as_array().unwrap();
    let mut p = task.clone().into_parts();
    p.created_at = times[0].as_str().unwrap().parse().unwrap();
    p.updated_at = times[1].as_str().unwrap().parse().unwrap();
    Task::new(p).unwrap()
}

/// `from` -> `to` as an edge of `kind`.
pub(crate) async fn relate(server: &ScratchServer, kind: LinkKind, from: &str, to: &str) {
    let (from, to): (TaskId, TaskId) = (from.parse().unwrap(), to.parse().unwrap());
    server
        .sql(&format!("RELATE {}->{kind}->{};", rid(&from), rid(&to)))
        .await
        .unwrap();
}

/// Writes a note at its place in its task's history (`task_rev`, `task_seq`: its
/// `note_added` event's), under a random id.
pub(crate) async fn note(server: &ScratchServer, n: &Note, place: HistoryPosition) {
    note_as(server, "note", n, place).await;
}

/// Writes a note as the record `rid` (`note` for a random id, `note:⟨a⟩` for a chosen one).
pub(crate) async fn note_as(server: &ScratchServer, rid: &str, n: &Note, place: HistoryPosition) {
    server
        .sql(&format!(
            "CREATE {rid} CONTENT {{ task: {}, author: '{}', kind: '{}', body: {}, \
             created_at: d\"{}\", task_rev: {}, task_seq: {} }};",
            self::rid(&n.task),
            n.author,
            serde_json::to_value(n.kind).unwrap().as_str().unwrap(),
            serde_json::to_string(&n.body).unwrap(),
            n.created_at,
            place.task_rev.get(),
            place.seq,
        ))
        .await
        .unwrap();
}

/// Writes an event row from the entry the store should return, with `machine` as its machine.
pub(crate) async fn event(server: &ScratchServer, e: &HistoryEntry, machine: &str) {
    let task = e.task.as_ref().unwrap();
    let actor = match serde_json::to_value(&e.actor).unwrap() {
        Value::Object(o) => o.values().next().unwrap().as_str().unwrap().to_owned(),
        other => panic!("{other}"),
    };
    let verb = serde_json::to_value(e.verb).unwrap();
    let opt = |v: &Option<Value>| {
        v.as_ref()
            .map_or_else(|| "NONE".to_owned(), |v| surql(v, None))
    };
    server
        .sql(&format!(
            "CREATE event:⟨{id}⟩ CONTENT {{ task: {task}, task_rev: {rev}, task_seq: {seq}, \
             actor: '{actor}', machine: '{machine}', verb: {verb}, before: {before}, \
             after: {after}, at: d\"{at}\" }};",
            id = e.id,
            task = rid(&task.id),
            rev = task.position.task_rev.get(),
            seq = task.position.seq,
            verb = verb,
            before = opt(&e.before),
            after = opt(&e.after),
            at = e.at
        ))
        .await
        .unwrap();
}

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

/// A migrated `memory` server and the store, signed in as `musterd`; `None` to skip.
pub(crate) async fn env() -> Option<(ScratchServer, SurrealStore)> {
    env_on(Storage::Memory).await
}

/// The same on `storage`: `surrealkv:`, production's engine, for the id-order tests, since
/// P0.1 saw its unordered scan change order between runs (docs/testing.md).
pub(crate) async fn env_on(storage: Storage) -> Option<(ScratchServer, SurrealStore)> {
    let server = ScratchServer::start_or_skip(storage).await?;
    let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    let store = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
        .await
        .unwrap();
    Some((server, store))
}
