//! The text the search index holds (docs/search-index.md): [`crate::Store::task_texts`] and
//! [`crate::Store::index_texts`] on SurrealDB.
//!
//! A task's notes are unbounded, and each may be 4 MiB, but the index holds only the newest
//! [`NOTES_BYTES`] of them. So each read takes the notes' places and lengths first
//! ([`NOTE_SIZES_OF`], [`NOTE_SIZES_IN_RANGE`]), picks each task's newest notes until their
//! lengths reach the cap, and only then reads those notes' bodies ([`NOTE_BODIES`]): `musterd`
//! never holds more of a task's notes than the cap and the one note that crosses it. A page of
//! [`crate::Store::index_texts`] is chosen the same way, from the tasks' and the kept notes'
//! lengths, before any text is read. Lengths are SurrealDB's `string::len`, in characters,
//! which a text's bytes are never fewer than, so reading notes until their characters reach
//! the cap reads at least the cap's bytes. Of a body and of each note only the first
//! [`INDEXED_CHARS`] characters are read, which is all the index holds, and count towards the
//! cap and a page's budget. The notes' bodies of one read are fetched in parts, each a reply
//! of half [`crate::ConnectOptions::max_reply`] and at most one note more: the cap counts
//! characters, so the kept notes of 16 tasks can pass 64 MiB of four-byte text (GitHub #588).
//! Each read is one snapshot.

use core::num::NonZeroU64;
use std::collections::BTreeMap;

use muster_core::{INDEXED_CHARS, NOTES_BYTES, ProjectKey, TaskId, TaskNumber, TaskText};
use serde::Deserialize;
use surrealdb::types::{RecordId, RecordIdKey, SurrealValue, Value};

use crate::commit::task_record;
use crate::read::{BadRecord, task_id};
use crate::surreal::{Fail, Param, Stmt, SurrealStore, Tx};
use crate::{INDEX_PAGE, Missing, StoreError, StoreResult, within_bytes};

const IDS: Param = Param::new("ids");
const ID: Param = Param::new("id");
const NOTES: Param = Param::new("notes");
const PROJECT_KEY: Param = Param::new("project_key");
const FROM_NUMBER: Param = Param::new("from_number");
const PAGE: Param = Param::new("page");
const FIRST: Param = Param::new("first");
const LAST: Param = Param::new("last");
const CAP: Param = Param::new("cap");

/// The project exists.
const PROJECT_EXISTS: &str = "SELECT VALUE id FROM $id";
/// A page of one project's tasks' keys and the length of their title and body: the record
/// range after `$from_number`, as `TASKS_IN_PROJECT` reads it (a paged range scan, in key
/// order, with no `ORDER BY`; the rows are sorted again here all the same).
const TEXT_SIZES_IN_PROJECT: &str = "SELECT record::id(id) AS key, \
    string::len(title) + math::min([string::len(body), $cap]) AS size \
    FROM task:[$project_key, $from_number]>..[$project_key, ..] LIMIT $page";
/// The title and body of the tasks of `$ids`.
const TEXTS_BY_ID: &str =
    "SELECT record::id(id) AS key, title, string::slice(body, 0, $cap) AS body FROM $ids";
/// The place and length of each note of one task, through `note_task`.
const NOTE_SIZES_OF: &str = "SELECT id, task, task_rev, task_seq, string::len(body) AS size \
    FROM note WHERE task = $id";
/// The same for every task from `$first` to `$last`, a range of one project's tasks.
const NOTE_SIZES_IN_RANGE: &str = "SELECT id, task, task_rev, task_seq, \
    string::len(body) AS size FROM note WHERE task >= $first AND task <= $last";
/// What a row of [`NOTE_BODIES`]' reply takes beside its body, more than enough.
const NOTE_ROW_BYTES: u64 = 256;
/// The bodies of the notes of `$notes`.
const NOTE_BODIES: &str =
    "SELECT task, task_rev, task_seq, string::slice(body, 0, $cap) AS body FROM $notes";

#[derive(Debug, Deserialize)]
struct SizeRow {
    key: (String, u32),
    size: u64,
}

#[derive(Debug, Deserialize)]
struct TextRow {
    key: (String, u32),
    title: String,
    body: String,
}

#[derive(Debug, SurrealValue)]
struct NoteSize {
    id: RecordId,
    task: RecordId,
    task_rev: i64,
    task_seq: i64,
    size: i64,
}

#[derive(Debug, SurrealValue)]
struct NoteBody {
    task: RecordId,
    task_rev: i64,
    task_seq: i64,
    body: String,
}

/// A note's place: its task and its place in the task's history, unique (`note_task`).
type Place = (TaskId, i64, i64);

/// A note a task's text keeps: its record, its place, and its length as it is read.
type Note = (RecordId, Place, u64);

/// The notes a task's text keeps, newest first, and their length.
type Kept = BTreeMap<TaskId, (Vec<Note>, u64)>;

/// The task a note's `task` field names.
fn task_of(record: &RecordId) -> Result<TaskId, Fail> {
    let RecordIdKey::Array(key) = &record.key else {
        return Err(BadRecord::Key("task").into());
    };
    let key = <(String, u32)>::from_value(Value::Array(key.clone()))
        .map_err(|_| BadRecord::Key("task"))?;
    Ok(task_id(key)?)
}

/// [`INDEXED_CHARS`], as a query binds it.
fn indexed_chars() -> i64 {
    i64::try_from(INDEXED_CHARS).unwrap_or(i64::MAX)
}

fn decode<T: for<'de> Deserialize<'de>>(row: serde_json::Value) -> Result<T, Fail> {
    serde_json::from_value(row).map_err(|e| BadRecord::Fields(e).into())
}

/// The notes of each task that its text keeps, newest first, and their length: newest first
/// until their lengths and their lines' ends reach [`NOTES_BYTES`], the note that reaches it
/// included.
fn kept_notes(sizes: Vec<NoteSize>) -> Result<Kept, Fail> {
    let mut by_task: BTreeMap<TaskId, Vec<NoteSize>> = BTreeMap::new();
    for note in sizes {
        let task = task_of(&note.task)?;
        by_task.entry(task).or_default().push(note);
    }
    let cap = u64::try_from(NOTES_BYTES).unwrap_or(u64::MAX);
    Ok(by_task
        .into_iter()
        .map(|(task, mut notes)| {
            notes.sort_by_key(|n| core::cmp::Reverse((n.task_rev, n.task_seq)));
            let mut kept = Vec::new();
            let mut total = 0_u64;
            for note in notes {
                if total >= cap {
                    break;
                }
                let size = u64::try_from(note.size.min(indexed_chars())).unwrap_or(0);
                total = total.saturating_add(size + 1);
                kept.push((note.id, (task.clone(), note.task_rev, note.task_seq), size));
            }
            (task, (kept, total.min(cap)))
        })
        .collect())
}

/// The bodies of `notes`, by place, read in parts whose replies each come to `reply` bytes
/// and at most one note more: a character is four bytes at most.
async fn note_bodies(
    tx: &Tx,
    mut notes: Vec<(RecordId, u64)>,
    reply: u64,
) -> Result<BTreeMap<Place, String>, Fail> {
    let mut bodies = BTreeMap::new();
    while !notes.is_empty() {
        let fit = within_bytes(
            notes.iter().map(|(_, chars)| 4 * chars + NOTE_ROW_BYTES),
            NonZeroU64::new(reply).unwrap_or(NonZeroU64::MIN),
        );
        let rest = notes.split_off(fit);
        let part: Vec<RecordId> = notes.into_iter().map(|(record, _)| record).collect();
        notes = rest;
        let stmt = Stmt::new(NOTE_BODIES)
            .bind(NOTES, part)
            .bind(CAP, indexed_chars());
        let mut res = tx.run(stmt).await?;
        let rows: Vec<NoteBody> = res.take(0)?;
        for n in rows {
            bodies.insert((task_of(&n.task)?, n.task_rev, n.task_seq), n.body);
        }
    }
    Ok(bodies)
}

/// The texts of `ids` that exist, in that order, with the notes `kept` names, each read here,
/// the notes' bodies in replies of about `reply` bytes at most ([`note_bodies`]).
async fn texts(tx: &Tx, ids: &[TaskId], kept: Kept, reply: u64) -> Result<Vec<TaskText>, Fail> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let records: Vec<RecordId> = ids.iter().map(task_record).collect();
    let stmt = Stmt::new(TEXTS_BY_ID)
        .bind(IDS, records)
        .bind(CAP, indexed_chars());
    let mut res = tx.run(stmt).await?;
    let rows: Vec<serde_json::Value> = res.take(0)?;
    let mut read = BTreeMap::new();
    for row in rows {
        let row: TextRow = decode(row)?;
        read.insert(task_id(row.key)?, (row.title, row.body));
    }
    let wanted: Vec<(RecordId, u64)> = kept
        .values()
        .flat_map(|(notes, _)| {
            notes
                .iter()
                .map(|(record, _, chars)| (record.clone(), *chars))
        })
        .collect();
    let mut bodies = note_bodies(tx, wanted, reply).await?;
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        let Some((title, body)) = read.remove(id) else {
            continue;
        };
        let mut text = TaskText::new(id.clone(), title, body);
        if let Some((notes, _)) = kept.get(id) {
            for (_, place, _) in notes {
                let body = bodies.remove(place).unwrap_or_default();
                if !text.add_older_note(&body) {
                    break;
                }
            }
        }
        out.push(text);
    }
    Ok(out)
}

/// [`crate::Store::task_texts`].
pub(crate) async fn task_texts(store: &SurrealStore, ids: &[TaskId]) -> StoreResult<Vec<TaskText>> {
    let reply = store.max_reply() / 2;
    store
        .read(|tx| async move {
            let result = async {
                let mut sizes = Vec::new();
                for id in ids {
                    let mut res = tx
                        .run(Stmt::new(NOTE_SIZES_OF).bind(ID, task_record(id)))
                        .await?;
                    let rows: Vec<NoteSize> = res.take(0)?;
                    sizes.extend(rows);
                }
                texts(&tx, ids, kept_notes(sizes)?, reply).await
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::index_texts`].
pub(crate) async fn index_texts(
    store: &SurrealStore,
    project: &ProjectKey,
    after: Option<TaskNumber>,
    bytes: NonZeroU64,
) -> StoreResult<Vec<TaskText>> {
    let reply = store.max_reply() / 2;
    store
        .read(|tx| async move {
            let result = async {
                let mut res = tx
                    .run(
                        Stmt::new(PROJECT_EXISTS)
                            .bind(ID, RecordId::new("project", project.as_str())),
                    )
                    .await?;
                let found: Vec<RecordId> = res.take(0)?;
                if found.is_empty() {
                    return Err(Fail::Store(StoreError::NotFound(Missing::Project(
                        project.clone(),
                    ))));
                }
                let from = after.map_or(0, |n| i64::from(n.get()));
                let mut res = tx
                    .run(
                        Stmt::new(TEXT_SIZES_IN_PROJECT)
                            .bind(PROJECT_KEY, project.as_str().to_owned())
                            .bind(FROM_NUMBER, from)
                            .bind(PAGE, i64::from(INDEX_PAGE.get()))
                            .bind(CAP, indexed_chars()),
                    )
                    .await?;
                let rows: Vec<serde_json::Value> = res.take(0)?;
                let mut tasks = Vec::with_capacity(rows.len());
                for row in rows {
                    let row: SizeRow = decode(row)?;
                    tasks.push((task_id(row.key)?, row.size));
                }
                tasks.sort_by(|a, b| a.0.cmp(&b.0));
                let (Some((first, _)), Some((last, _))) = (tasks.first(), tasks.last()) else {
                    return Ok(Vec::new());
                };
                let mut res = tx
                    .run(
                        Stmt::new(NOTE_SIZES_IN_RANGE)
                            .bind(FIRST, task_record(first))
                            .bind(LAST, task_record(last)),
                    )
                    .await?;
                let mut kept = kept_notes(res.take(0)?)?;
                let fit = within_bytes(
                    tasks.iter().map(|(id, size)| {
                        size.saturating_add(kept.get(id).map_or(0, |(_, notes)| *notes))
                    }),
                    bytes,
                );
                tasks.truncate(fit);
                let ids: Vec<TaskId> = tasks.into_iter().map(|(id, _)| id).collect();
                kept.retain(|id, _| ids.binary_search(id).is_ok());
                texts(&tx, &ids, kept, reply).await
            }
            .await;
            (tx, result)
        })
        .await
}
