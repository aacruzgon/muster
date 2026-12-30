//! Idempotency records (docs/concurrency.md, "Idempotency is stored with the write"): one per
//! agent and key, `request:[agent, key]`, holding the request's hash and the response first
//! sent, written in the same transaction as the write so no crash can separate them. Records
//! are kept 24 hours; D3's cleanup deletes older ones through [`crate::Store::purge_requests`],
//! which is [`purge`].
//!
//! [`crate::surreal::SurrealStore::write_once`] is the one caller of [`lookup`] and [`store`]:
//! every idempotent write goes through it.

use jiff::Timestamp;
use surrealdb::types::{Array, Bytes, RecordId, SurrealValue, Value};

use crate::surreal::{Fail, Param, Stmt, SurrealStore, Tx, to_datetime};
use crate::{RequestHash, StoreError, StoreResult, StoredResponse, WriteContext};

const ID: Param = Param::new("id");
const HASH: Param = Param::new("hash");
const STATUS: Param = Param::new("status");
const CONTENT_TYPE: Param = Param::new("content_type");
const BODY: Param = Param::new("body");
const CREATED_AT: Param = Param::new("created_at");
const BEFORE_TIME: Param = Param::new("before_time");

/// What the `request` record says about a write's key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Lookup {
    /// No record: the write runs.
    New,
    /// The same agent sent the same request with this key before: this is its response.
    Replay(StoredResponse),
    /// The key was used before with a different request.
    Reused,
}

/// The record's id: `request:[agent, key]`, so two agents, or two machines, never share one.
pub(crate) fn record_id(ctx: &WriteContext) -> RecordId {
    let key: Array = vec![
        Value::String(ctx.agent.to_string()),
        Value::String(ctx.idempotency.as_str().to_owned()),
    ]
    .into();
    RecordId::new("request", key)
}

/// The hash as the record stores it: 64 lowercase hex digits.
pub(crate) fn hex(hash: &RequestHash) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(64);
    for b in hash.0 {
        s.push(char::from(DIGITS[usize::from(b >> 4)]));
        s.push(char::from(DIGITS[usize::from(b & 0x0f)]));
    }
    s
}

/// A response as the record stores it.
#[derive(Debug, SurrealValue)]
struct ResponseRow {
    status: i64,
    content_type: String,
    body: Bytes,
}

/// The fields `lookup` reads.
#[derive(Debug, SurrealValue)]
struct RequestRow {
    hash: String,
    response: ResponseRow,
}

/// A stored response the schema should have refused: a bug, reported loudly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("request record holds HTTP status {0}, outside 100..=599")]
pub(crate) struct BadStoredStatus(pub(crate) i64);

/// Reads the write's `request` record, in the write's transaction.
pub(crate) async fn lookup(tx: &Tx, ctx: &WriteContext) -> Result<Lookup, Fail> {
    let mut res = tx
        .run(Stmt::new("SELECT hash, response FROM ONLY $id").bind(ID, record_id(ctx)))
        .await?;
    let row: Option<RequestRow> = res.take(0)?;
    let Some(row) = row else {
        return Ok(Lookup::New);
    };
    if row.hash != hex(&ctx.request_hash) {
        return Ok(Lookup::Reused);
    }
    let status = u16::try_from(row.response.status)
        .ok()
        .filter(|s| (100..=599).contains(s))
        .ok_or_else(|| {
            Fail::Store(StoreError::Unavailable(Box::new(BadStoredStatus(
                row.response.status,
            ))))
        })?;
    Ok(Lookup::Replay(StoredResponse {
        status,
        content_type: row.response.content_type,
        body: row.response.body.to_vec(),
    }))
}

/// Writes the write's `request` record with the response first sent, in the write's
/// transaction. `CREATE`, so a concurrent request with the same key conflicts on it, and its
/// retry finds this response.
pub(crate) async fn store(
    tx: &Tx,
    ctx: &WriteContext,
    response: &StoredResponse,
) -> Result<(), Fail> {
    tx.run(
        Stmt::new(
            "CREATE $id SET hash = $hash, \
             response = { status: $status, content_type: $content_type, body: $body }, \
             created_at = $created_at RETURN NONE",
        )
        .bind(ID, record_id(ctx))
        .bind(HASH, hex(&ctx.request_hash))
        .bind(STATUS, i64::from(response.status))
        .bind(CONTENT_TYPE, response.content_type.clone())
        .bind(BODY, Bytes::from(response.body.clone()))
        .bind(CREATED_AT, to_datetime(ctx.now)?),
    )
    .await?;
    Ok(())
}

/// Deletes the `request` records written before `before` (D3 passes 24 hours ago), in one
/// transaction, and returns how many. Records written at `before` or later stay.
pub(crate) async fn purge(store: &SurrealStore, before: Timestamp) -> StoreResult<u64> {
    let before = to_datetime(before).map_err(|e| StoreError::Unavailable(Box::new(e)))?;
    let before = &before;
    store
        .write(|tx| async move {
            let result = async {
                let mut res = tx
                    .run(
                        Stmt::new("DELETE request WHERE created_at < $before_time RETURN VALUE id")
                            .bind(BEFORE_TIME, *before),
                    )
                    .await?;
                let deleted: Vec<Value> = res.take(0)?;
                u64::try_from(deleted.len())
                    .map_err(|_| Fail::Store(StoreError::Unavailable(Box::new(CountOverflow))))
            }
            .await;
            (tx, result)
        })
        .await
}

/// A count that doesn't fit a `u64`, which no 64-bit target can produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the count of deleted records doesn't fit 64 bits")]
pub(crate) struct CountOverflow;

#[cfg(test)]
mod tests {
    use core::sync::atomic::{AtomicU32, Ordering};
    use core::time::Duration;

    use jiff::SignedDuration;
    use tokio::sync::Barrier;

    use super::*;
    use crate::surreal::tests::{answered, counter, ctx, mem_store, migrated, raw};
    use crate::surreal::{ConnectOptions, Credentials, Step};
    use crate::test_runtime::run;
    use crate::{StoreError, Written};

    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "a `Respond` takes its result by reference"
    )]
    fn respond(n: &i64) -> StoredResponse {
        StoredResponse {
            status: 201,
            content_type: "application/json".to_owned(),
            body: format!("{{\"n\":{n}}}").into_bytes(),
        }
    }

    /// The write every test makes: `counter:replay` plus one, returning the new value.
    async fn bump(tx: Tx) -> Step<i64> {
        let result = async {
            let mut res = tx
                .run(Stmt::new("UPSERT counter:replay SET n += 1 RETURN VALUE n"))
                .await?;
            let n: Option<i64> = res.take(0)?;
            Ok(n.unwrap_or_default())
        }
        .await;
        (tx, result)
    }

    async fn replays(store: &SurrealStore) -> i64 {
        counter(&raw(store), "SELECT VALUE n FROM ONLY counter:replay").await
    }

    #[test]
    fn the_same_request_again_replays_the_first_response_and_writes_nothing() {
        run(|| async {
            let store = mem_store().await;
            let now = Timestamp::now();
            let first = ctx("mac:w1", "key-1", 1, now);
            let w = store.write_once(&first, &respond, bump).await.unwrap();
            assert_eq!(w, Written::Fresh(1));
            assert_eq!(replays(&store).await, 1);

            // The same agent, key and request, later: the stored response, byte for byte.
            let again = ctx("mac:w1", "key-1", 1, now + SignedDuration::from_secs(5));
            let w = store.write_once(&again, &respond, bump).await.unwrap();
            assert_eq!(w, Written::Replayed(respond(&1)));
            assert_eq!(replays(&store).await, 1, "a replay writes nothing");

            // The same key with a different request is refused, and writes nothing.
            let other = ctx("mac:w1", "key-1", 2, now);
            let e = store.write_once(&other, &respond, bump).await.unwrap_err();
            assert!(matches!(e, StoreError::KeyReused), "{e:?}");
            assert_eq!(e.exit_code(), muster_core::ExitCode::BadInput);
            assert_eq!(replays(&store).await, 1);

            // Another agent's key of the same spelling is its own: request:[agent, key].
            for agent in ["mac:w2", "debian:w1"] {
                let theirs = ctx(agent, "key-1", 1, now);
                assert!(matches!(
                    store.write_once(&theirs, &respond, bump).await.unwrap(),
                    Written::Fresh(_)
                ));
            }
            assert_eq!(replays(&store).await, 3);
        });
    }

    #[test]
    fn a_failed_write_stores_no_response() {
        run(|| async {
            let store = mem_store().await;
            let c = ctx("mac:w1", "key-f", 1, Timestamp::now());
            let e = store
                .write_once(&c, &respond, |tx| async move {
                    let (tx, _) = bump(tx).await;
                    (tx, Err::<i64, _>(Fail::Store(StoreError::Cycle)))
                })
                .await
                .unwrap_err();
            assert!(matches!(e, StoreError::Cycle));
            // Neither the write nor the record committed: the retry runs fresh.
            let w = store.write_once(&c, &respond, bump).await.unwrap();
            assert_eq!(w, Written::Fresh(1));
        });
    }

    /// Two requests with one key at once: both find no record and both create it, so one
    /// conflicts, and its retry finds the other's response (docs/concurrency.md). A racer may
    /// be busy, and then asks again ([`answered()`]).
    async fn concurrent_requests_with_one_key_write_once(store: SurrealStore) {
        let c = ctx("mac:w1", "key-race", 7, Timestamp::now());
        let barrier = Barrier::new(2);
        let bodies = AtomicU32::new(0);
        let (c, barrier, bodies) = (&c, &barrier, &bodies);
        let racer = || async {
            let first = AtomicU32::new(0);
            let first = &first;
            let store = &store;
            let answer = answered(|| {
                store.write_once(c, &respond, |tx| async move {
                    bodies.fetch_add(1, Ordering::SeqCst);
                    if first.fetch_add(1, Ordering::SeqCst) == 0 {
                        // Both have read `request:[agent, key]` and found nothing.
                        tokio::time::timeout(Duration::from_secs(10), barrier.wait())
                            .await
                            .expect("both racers reached their write");
                    }
                    bump(tx).await
                })
            });
            answer.await.unwrap()
        };
        let (a, b) = tokio::join!(racer(), racer());
        // Both ran their write (the barrier proves they overlapped); one committed it.
        //
        // A body can run a third time, harmlessly. SurrealKV validates a commit in its commit
        // ring before its flusher makes it visible, and the commit returns only once it is
        // visible. So the loser's retry can begin while the winner's commit is validated but not
        // yet visible: its lookup finds no record, its body runs again, and its commit conflicts
        // with the winner's, exactly as the first did; the next retry finds the record and
        // replays. Traced in S1b (1 run in about 1,000 under load): the retry's lookup ran
        // 29 ms before the winner's commit returned, and its commit conflicted 0.4 ms before it
        // did. A retry never misses a commit that has returned, and every attempt but one
        // conflicts, so what must hold is the outcome below, not the count of bodies.
        assert!(bodies.load(Ordering::SeqCst) >= 2);
        let mut outcomes = [a, b];
        outcomes.sort_by_key(|w| matches!(w, Written::Replayed(_)));
        assert_eq!(outcomes[0], Written::Fresh(1));
        assert_eq!(outcomes[1], Written::Replayed(respond(&1)));
        // One write committed, and one request record, holding its response.
        assert_eq!(replays(&store).await, 1);
        let mut res = raw(&store)
            .run(Stmt::new("SELECT VALUE response.status FROM request"))
            .await
            .unwrap();
        let stored: Vec<i64> = res.take(0).unwrap();
        assert_eq!(stored, [201]);
    }

    /// The same race with bodies that write different records, so the only record both
    /// transactions write is `request:[agent, key]`: the conflict, and so the replay, come from
    /// that record alone (P0.5, 4.6).
    #[test]
    fn concurrent_requests_conflict_on_the_request_record_alone() {
        run(|| async {
            let store = mem_store().await;
            let c = ctx("mac:w1", "key-own", 9, Timestamp::now());
            let barrier = Barrier::new(2);
            let bodies = AtomicU32::new(0);
            let (c, barrier, bodies, store) = (&c, &barrier, &bodies, &store);
            let racer = |own: &'static str| async move {
                let first = AtomicU32::new(0);
                let first = &first;
                let answer = answered(|| {
                    store.write_once(c, &respond, |tx| async move {
                        bodies.fetch_add(1, Ordering::SeqCst);
                        if first.fetch_add(1, Ordering::SeqCst) == 0 {
                            tokio::time::timeout(Duration::from_secs(10), barrier.wait())
                                .await
                                .expect("both racers reached their write");
                        }
                        let result = async {
                            tx.run(Stmt::new(own)).await?;
                            Ok(1)
                        }
                        .await;
                        (tx, result)
                    })
                });
                answer.await.unwrap()
            };
            let (a, b) = tokio::join!(
                racer("UPSERT counter:a SET n += 1"),
                racer("UPSERT counter:b SET n += 1")
            );
            // Both ran (the barrier proves it); a third run is possible and harmless, as in
            // `concurrent_requests_with_one_key_write_once`: what must hold is one Fresh, one
            // Replayed and one committed write.
            assert!(bodies.load(Ordering::SeqCst) >= 2);
            let mut outcomes = [a, b];
            outcomes.sort_by_key(|w| matches!(w, Written::Replayed(_)));
            assert_eq!(outcomes[0], Written::Fresh(1));
            assert_eq!(outcomes[1], Written::Replayed(respond(&1)));
            // Exactly one body's write committed.
            let mut res = raw(store)
                .run(Stmt::new("SELECT VALUE n FROM counter"))
                .await
                .unwrap();
            let committed: Vec<i64> = res.take(0).unwrap();
            assert_eq!(committed, [1]);
        });
    }

    #[test]
    fn concurrent_requests_with_one_key_write_once_on_mem() {
        run(|| async { concurrent_requests_with_one_key_write_once(mem_store().await).await });
    }

    #[test]
    fn concurrent_requests_with_one_key_write_once_on_surrealkv() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = format!("surrealkv://{}", dir.path().join("db").display());
        run(move || async move {
            let options = crate::surreal::tests::patient(ConnectOptions::new(
                endpoint,
                "muster",
                "main",
                Credentials::Unauthenticated,
            ));
            concurrent_requests_with_one_key_write_once(migrated(options).await).await;
        });
    }

    /// Four requests with one key at once, `rounds` times, each on a key and a record of its
    /// own: every first attempt waits at a barrier until all four have read the request record
    /// and found nothing, each retry waits a random 0–30 ms before its body, and each body a
    /// random 0–15 ms before its commit, so commits, retries and lookups interleave every way.
    /// Whatever the order, one answer is `Fresh`, every other replays its response (or, if the
    /// winner's commit stays invisible past every retry, is `Busy`), and exactly one write is
    /// committed: a retry that misses a commit not yet visible conflicts with it (S1b's trace).
    async fn many_requests_with_one_key_write_once(store: &SurrealStore, rounds: u32) {
        const RACERS: usize = 4;
        for round in 0..rounds {
            let context = ctx("mac:w1", &format!("key-many-{round}"), 5, Timestamp::now());
            let own = RecordId::new("counter", format!("many{round}"));
            let barrier = Barrier::new(RACERS);
            let (context, own, barrier) = (&context, &own, &barrier);
            let racer = || async move {
                let attempts = AtomicU32::new(0);
                let attempts = &attempts;
                store
                    .write_once(context, &respond, |tx| async move {
                        if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                            tokio::time::timeout(Duration::from_secs(10), barrier.wait())
                                .await
                                .expect("every racer reached its write");
                        } else {
                            tokio::time::sleep(Duration::from_millis(fastrand::u64(0..30))).await;
                        }
                        let result = async {
                            let mut res = tx
                                .run(
                                    Stmt::new("UPSERT $id SET n += 1 RETURN VALUE n")
                                        .bind(ID, own.clone()),
                                )
                                .await?;
                            let n: Option<i64> = res.take(0)?;
                            Ok(n.unwrap_or_default())
                        }
                        .await;
                        tokio::time::sleep(Duration::from_millis(fastrand::u64(0..15))).await;
                        (tx, result)
                    })
                    .await
            };
            let outcomes = tokio::join!(racer(), racer(), racer(), racer());
            let (mut fresh, mut others) = (0, 0);
            for outcome in [outcomes.0, outcomes.1, outcomes.2, outcomes.3] {
                match outcome {
                    Ok(Written::Fresh(n)) => {
                        assert_eq!(n, 1, "round {round}");
                        fresh += 1;
                    }
                    Ok(Written::Replayed(r)) => {
                        assert_eq!(r, respond(&1), "round {round}");
                        others += 1;
                    }
                    Err(StoreError::Busy) => others += 1,
                    Err(e) => panic!("round {round}: {e:?}"),
                }
            }
            assert_eq!((fresh, others), (1, RACERS - 1), "round {round}");
            let mut res = raw(store)
                .run(Stmt::new("SELECT VALUE n FROM ONLY $id").bind(ID, own.clone()))
                .await
                .unwrap();
            let committed: Option<i64> = res.take(0).unwrap();
            assert_eq!(committed, Some(1), "round {round}: one write committed");
        }
        let mut res = raw(store)
            .run(Stmt::new(
                "SELECT VALUE count() FROM request WHERE string::starts_with(record::id(id)[1], \
                 'key-many-') GROUP ALL",
            ))
            .await
            .unwrap();
        let records: Vec<i64> = res.take(0).unwrap();
        assert_eq!(records, [i64::from(rounds)], "one request record per key");
    }

    #[test]
    fn many_requests_with_one_key_write_once_on_mem() {
        run(|| async { many_requests_with_one_key_write_once(&mem_store().await, 30).await });
    }

    #[test]
    fn many_requests_with_one_key_write_once_on_surrealkv() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = format!("surrealkv://{}", dir.path().join("db").display());
        run(move || async move {
            let options = crate::surreal::tests::patient(ConnectOptions::new(
                endpoint,
                "muster",
                "main",
                Credentials::Unauthenticated,
            ));
            many_requests_with_one_key_write_once(&migrated(options).await, 30).await;
        });
    }

    /// The same against production's engine and protocol: a `surreal start` on `surrealkv`,
    /// over WebSocket, as `musterd`.
    #[test]
    fn many_requests_with_one_key_write_once_on_a_surrealkv_server() {
        use muster_testkit::surreal::{ScratchServer, Storage};

        use crate::surreal::Connection;
        use crate::surreal::tests::as_user;
        run(|| async {
            let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
                return;
            };
            let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
                .await
                .unwrap();
            let _ = crate::migrate::migrate(&admin).await.unwrap();
            let store = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
                .await
                .unwrap();
            many_requests_with_one_key_write_once(&store, 30).await;
        });
    }

    #[test]
    fn purging_deletes_only_records_written_before_the_cutoff() {
        run(|| async {
            let store = mem_store().await;
            let now = Timestamp::now();
            let cutoff = now - SignedDuration::from_hours(24);
            let at = |key: &str, t: Timestamp| ctx("mac:w1", key, 1, t);
            let old = at("old", cutoff - SignedDuration::from_secs(1));
            let edge = at("edge", cutoff);
            let new = at("new", now);
            for c in [&old, &edge, &new] {
                let _ = store.write_once(c, &respond, bump).await.unwrap();
            }
            assert_eq!(purge(&store, cutoff).await.unwrap(), 1);
            assert_eq!(
                purge(&store, cutoff).await.unwrap(),
                0,
                "nothing left to purge"
            );
            // The purged key is free again; the others still replay.
            assert!(matches!(
                store.write_once(&old, &respond, bump).await.unwrap(),
                Written::Fresh(_)
            ));
            for c in [&edge, &new] {
                assert!(matches!(
                    store.write_once(c, &respond, bump).await.unwrap(),
                    Written::Replayed(_)
                ));
            }
        });
    }

    #[test]
    fn the_hash_is_64_lowercase_hex_digits() {
        let mut bytes = [0u8; 32];
        bytes[0] = 0xab;
        bytes[31] = 0x0f;
        let s = hex(&RequestHash(bytes));
        assert_eq!(s.len(), 64);
        assert!(s.starts_with("ab00"));
        assert!(s.ends_with("000f"));
        assert!(
            s.chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        );
    }
}
