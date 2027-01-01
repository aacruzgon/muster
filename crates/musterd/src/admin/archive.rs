//! `musterd admin archive-events`: the event archive's selection and delete (roadmap B3;
//! docs/backup-and-recovery.md, "Event retention").
//!
//! Over the admin socket the running `musterd` answers both, by its own clock and under its
//! clock guard. With `--direct`, this process holds the exclusive admin lock, connects as
//! `muster_admin` and uses its own clock, the same machine's, under the same guard.
//!
//! The two are separate commands so `deploy/backup/archive-events` writes the selected
//! events out, encrypted and synced, before it asks for their delete.

use std::fs::{self, File, Permissions};
use std::io::{self, Write};
use std::num::NonZeroU32;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use muster_core::{ClockCheck, EventId, HistoryEntry, TaskId};
use muster_store::{ArchivableEvents, Store, SurrealStore};
use serde::Serialize;

use crate::admin::define_users::MUSTER_ADMIN;
use crate::admin::env::Env;
use crate::admin::error::AdminError;
use crate::admin::socket::{self, MAX_REQUEST, Reply, Request, SocketError};
use crate::admin::{Setup, write_line};

/// Why the file of event ids for `archive-events delete` can't be used.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub(crate) enum ArchiveIdsError {
    /// The file can't be read.
    #[error("can't read the event ids in {}", .path.display())]
    Read {
        /// The file.
        path: PathBuf,
        /// What the read reported.
        #[source]
        source: io::Error,
    },
    /// The file isn't a JSON array of event ids.
    #[error("{} isn't a JSON array of event ids", .path.display())]
    Json {
        /// The file.
        path: PathBuf,
        /// What `serde_json` reported.
        #[source]
        source: serde_json::Error,
    },
}

/// What `archive-events select` prints.
#[derive(Debug, Serialize)]
struct SelectSummary {
    cutoff: Timestamp,
    count: usize,
    has_more: bool,
    /// The `--from` of the next `select`.
    #[serde(skip_serializing_if = "Option::is_none")]
    next: Option<TaskId>,
}

/// What `archive-events delete` prints.
#[derive(Debug, Serialize)]
struct DeleteSummary {
    deleted: u64,
}

/// `archive-events select` over the admin socket.
pub(crate) async fn select_over_socket(
    env: &Env,
    out_path: &Path,
    mut from: Option<TaskId>,
    limit: NonZeroU32,
    out: &mut impl Write,
) -> Result<(), AdminError> {
    let path = socket::path_in(env)?;
    let batch = loop {
        let request = Request::ArchivableEvents { limit, from };
        let batch = match socket::ask(&path, &request).await? {
            Reply::ArchivableEvents {
                cutoff,
                events,
                has_more,
                next,
            } => ArchivableEvents {
                cutoff,
                events,
                has_more,
                next,
            },
            Reply::Failed { code, message } => return Err(AdminError::Refused { code, message }),
            _ => return Err(SocketError::Mismatched.into()),
        };
        if ends(&batch) {
            break batch;
        }
        from = batch.next;
    };
    finish_select(out_path, &batch, out)
}

/// Whether a selection ends with `batch`. One that found nothing in its time goes on, so that
/// `select` answers no events only when none is left.
const fn ends(batch: &ArchivableEvents) -> bool {
    !batch.events.is_empty() || batch.next.is_none()
}

/// `archive-events select --direct`, while `musterd` is stopped.
pub(crate) async fn select_direct(
    setup: &Setup,
    env: &Env,
    out_path: &Path,
    mut from: Option<TaskId>,
    limit: NonZeroU32,
    out: &mut impl Write,
) -> Result<(), AdminError> {
    let _lock = socket::lock_for_admin(env).await?;
    let password = setup.password(MUSTER_ADMIN)?;
    let store = SurrealStore::open(setup.connect_options(MUSTER_ADMIN, &password)).await?;
    in_step(store.clock().check)?;
    let batch = loop {
        let now = Timestamp::now();
        let batch = store.archivable_events(now, from.as_ref(), limit).await?;
        if ends(&batch) {
            break batch;
        }
        from = batch.next;
    };
    finish_select(out_path, &batch, out)
}

fn finish_select(
    out_path: &Path,
    batch: &ArchivableEvents,
    out: &mut impl Write,
) -> Result<(), AdminError> {
    write_jsonl(out_path, &batch.events).map_err(|source| AdminError::ExportFile {
        path: out_path.to_owned(),
        source,
    })?;
    let summary = SelectSummary {
        cutoff: batch.cutoff,
        count: batch.events.len(),
        has_more: batch.has_more,
        next: batch.next.clone(),
    };
    let line =
        serde_json::to_string(&summary).map_err(|e| AdminError::Output(io::Error::other(e)))?;
    write_line(out, format_args!("{line}"))
}

/// `archive-events delete` over the admin socket.
pub(crate) async fn delete_over_socket(
    env: &Env,
    ids_file: &Path,
    out: &mut impl Write,
) -> Result<(), AdminError> {
    let batches = pack_id_batches(read_event_ids(ids_file)?);
    let path = socket::path_in(env)?;
    let mut total_deleted: u64 = 0;
    for batch in batches {
        let reply = socket::ask(&path, &Request::DeleteArchivedEvents { ids: batch }).await?;
        match reply {
            Reply::ArchivedEventsDeleted { deleted } => {
                total_deleted = total_deleted.saturating_add(deleted);
            }
            Reply::Failed { code, message } => return Err(AdminError::Refused { code, message }),
            _ => return Err(SocketError::Mismatched.into()),
        }
    }
    finish_delete(total_deleted, out)
}

/// `archive-events delete --direct`, while `musterd` is stopped.
pub(crate) async fn delete_direct(
    setup: &Setup,
    env: &Env,
    ids_file: &Path,
    out: &mut impl Write,
) -> Result<(), AdminError> {
    let _lock = socket::lock_for_admin(env).await?;
    let ids = read_event_ids(ids_file)?;
    let password = setup.password(MUSTER_ADMIN)?;
    let store = SurrealStore::open(setup.connect_options(MUSTER_ADMIN, &password)).await?;
    in_step(store.clock().check)?;
    let deleted = store.delete_archived_events(Timestamp::now(), &ids).await?;
    finish_delete(deleted, out)
}

fn finish_delete(deleted: u64, out: &mut impl Write) -> Result<(), AdminError> {
    let line = serde_json::to_string(&DeleteSummary { deleted })
        .map_err(|e| AdminError::Output(io::Error::other(e)))?;
    write_line(out, format_args!("{line}"))
}

/// Refuses while the clock is behind the change feed: the cut-off comes from it.
fn in_step(check: ClockCheck) -> Result<(), AdminError> {
    match check {
        ClockCheck::Ahead => Ok(()),
        _ => Err(AdminError::ClockBehind),
    }
}

/// Writes `events` as JSON Lines to `dest`, mode `0600`, synced, under its name only once
/// whole.
fn write_jsonl(dest: &Path, events: &[HistoryEntry]) -> io::Result<()> {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = dest.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "output path has no filename")
    })?;
    let partial = parent.join(format!(".{name}.partial.{}", std::process::id()));
    let write_res = (|| -> io::Result<()> {
        let mut file = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&partial)?;
        let mut buf = Vec::new();
        for event in events {
            buf.clear();
            serde_json::to_writer(&mut buf, event).map_err(io::Error::other)?;
            buf.push(b'\n');
            file.write_all(&buf)?;
        }
        file.sync_all()?;
        file.set_permissions(Permissions::from_mode(0o600))?;
        drop(file);
        fs::rename(&partial, dest)?;
        Ok(())
    })();
    if write_res.is_err() {
        fs::remove_file(&partial).ok();
    }
    write_res
}

/// Reads the JSON array of event ids in `path`.
fn read_event_ids(path: &Path) -> Result<Vec<EventId>, ArchiveIdsError> {
    let raw = fs::read(path).map_err(|source| ArchiveIdsError::Read {
        path: path.to_owned(),
        source,
    })?;
    serde_json::from_slice(&raw).map_err(|source| ArchiveIdsError::Json {
        path: path.to_owned(),
        source,
    })
}

/// Splits `ids` into requests of at most [`MAX_REQUEST`] bytes, newline included, in order:
/// an id is at most 64 characters, so any one fits. No ids still make one request, so the
/// server and its clock guard are still asked.
fn pack_id_batches(ids: Vec<EventId>) -> Vec<Vec<EventId>> {
    let max = usize::try_from(MAX_REQUEST).unwrap_or(usize::MAX);
    // An empty request's line, then each id's JSON string and its comma.
    let empty = serde_json::to_vec(&Request::DeleteArchivedEvents { ids: Vec::new() })
        .map_or(0, |line| line.len() + 1);
    let mut batches = Vec::new();
    let mut current = Vec::new();
    let mut used = empty;
    for id in ids {
        let len = id.as_str().len() + 3;
        if used + len > max {
            batches.push(core::mem::take(&mut current));
            used = empty;
        }
        used += len;
        current.push(id);
    }
    batches.push(current);
    batches
}

#[cfg(test)]
mod tests {
    use std::fs;

    use jiff::Timestamp;
    use muster_core::EventId;
    use muster_store::ArchivableEvents;

    use super::{ArchiveIdsError, ends, pack_id_batches, read_event_ids};
    use crate::admin::socket::{MAX_REQUEST, Request};

    /// A batch that found nothing in its time isn't the end: the job takes a count of 0 to mean
    /// that no event is left.
    #[test]
    fn a_selection_ends_with_events_or_with_none_left() {
        let batch = |events: usize, next: Option<&str>| {
            let event = serde_json::json!({
                "id": "ev1", "task": null, "actor": {"system": "admin"}, "verb": "expired",
                "before": null, "after": null, "at": "2024-01-01T00:00:00Z",
            });
            ArchivableEvents {
                cutoff: Timestamp::UNIX_EPOCH,
                events: vec![serde_json::from_value(event).unwrap(); events],
                has_more: next.is_some(),
                next: next.map(|task| task.parse().unwrap()),
            }
        };
        assert!(!ends(&batch(0, Some("uwb-2"))));
        assert!(ends(&batch(1, Some("uwb-2"))));
        assert!(ends(&batch(1, None)));
        assert!(ends(&batch(0, None)));
    }

    #[test]
    fn reads_a_json_array_of_ids_and_refuses_anything_else() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ids.json");
        fs::write(&path, r#"["ev1", "ev2"]"#).unwrap();
        let ids = read_event_ids(&path).unwrap();
        assert_eq!(
            ids,
            [EventId::new("ev1").unwrap(), EventId::new("ev2").unwrap()]
        );
        for bad in ["ev1\nev2\n", "[1]", "", r#"["has space"]"#] {
            fs::write(&path, bad).unwrap();
            let err = read_event_ids(&path).unwrap_err();
            assert!(
                matches!(err, ArchiveIdsError::Json { .. }),
                "{bad:?}: {err:?}"
            );
        }
        let err = read_event_ids(&dir.path().join("missing")).unwrap_err();
        assert!(matches!(err, ArchiveIdsError::Read { .. }), "{err:?}");
    }

    /// Every request fits, the ids keep their order, and a full request is really full.
    #[test]
    fn packs_ids_into_requests_that_fit() {
        let max = usize::try_from(MAX_REQUEST).unwrap();
        let len = |ids: &[EventId]| {
            serde_json::to_vec(&Request::DeleteArchivedEvents { ids: ids.to_vec() })
                .unwrap()
                .len()
                + 1
        };
        let ids: Vec<EventId> = (0..1000)
            .map(|i| EventId::new(format!("e{:0width$}", i, width = 1 + i % 30)).unwrap())
            .collect();
        let batches = pack_id_batches(ids.clone());
        assert!(batches.len() > 1, "{}", batches.len());
        for pair in batches.windows(2) {
            assert!(len(&pair[0]) <= max);
            let mut grown = pair[0].clone();
            grown.push(pair[1][0].clone());
            assert!(len(&grown) > max, "the next id would have fitted");
        }
        assert!(len(batches.last().unwrap()) <= max);
        assert_eq!(batches.concat(), ids);

        let none = pack_id_batches(Vec::new());
        assert_eq!(none, [Vec::<EventId>::new()]);
    }
}
