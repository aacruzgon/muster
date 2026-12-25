# Writes that stall after an idle gap (#101)

Measured on 2026-12-10 on the PC, on scratch servers, with `musterd` built from `169d256` and SurrealDB 4.0.1. [#101](https://github.com/aacruzgon/muster/issues/101) carries the decision; this note records the evidence.

**Verdict.** The stall is SurrealDB's full-text index compaction. A commit that writes to a `FULLTEXT` index (a note, a close's report, a task's title or body) wakes SurrealDB's index-compaction task. After a fixed 250 ms debounce the task runs a pass, and the pass keeps one runtime worker busy, without yielding, for as long as it takes: 0.5 to 0.9 s on N4's database. A write that reaches SurrealDB during the pass waits for it, whatever its kind. Back to back, writes seldom land in a pass: none did in the runs below, and 3 of 60 did (0.4 to 0.6 s) in the last run, `latency.py gaps` on a fresh copy. With 50 to 200 ms between them they often do. Nearly all of the pass is SurrealKV stepping over deleted keys: earlier passes delete the index's change entries, and the pass reads that range from its start. So the pass's cost grows with the index changes written since that key range was last compacted down to SurrealKV's last level. **`ALTER TABLE ... COMPACT` removes the stall until the deletes build up again.** The cause is upstream, and the mitigation open to Muster is a scheduled compaction ([below](#what-muster-can-do)).

## Conditions

- **Servers.** A copy of N4's database (`~/scratch/n4measure/run/data`, 6.8 GB: 50 projects of 10,000 tasks plus 8 partial ones, about 1.1 million writes; [its record](n4-memory-and-links.md#conditions)), on SurrealDB 4.0.1 at `127.0.0.1:18191` with the unit's flags and data path, and `musterd` at `100.99.23.103:7191`, each in a transient user unit. Some runs used SurrealDB 4.0.1's release binary. The profiled runs used SurrealDB 4.0.1 built from its tag with symbols and frame pointers (thin LTO, 16 codegen units in place of the release profile's fat LTO and single unit). Every run that changed the data started from a fresh copy. Nothing touched 7070 or 8000.
- **The probe.** One client on the PC claims a ready task by id, writes a note on it and closes it with a report, with a fixed sleep before each write. `latency.py gaps` is that probe ([Testing](../testing.md#client-side-latency)). Times are `musterd`'s own (`latency_us`), matched to each request by id, in ms. 40 cycles per gap make 120 writes.
- **Load.** Other workers' CI ran on the PC through most runs (load 4 to 26). The stall didn't depend on it: it showed at load 3.6 as at 26, and the controls ran under the same load.

## The stall

| Run | Gap | p50 | p95 | max | over 300 ms |
| --- | --- | --- | --- | --- | --- |
| claim, note, close | none | 8.6 | 14.5 | 16.0 | 0 of 90 |
| | 50 ms | 9.6 | 611 | 914 | 7 of 90 |
| | 200 ms | 15.3 | 595 | 705 | 18 of 90 |
| claim and close only, no report (no indexed text) | none | 5.6 | 6.6 | 7.3 | 0 of 80 |
| | 50 ms | 6.6 | 8.5 | 11.6 | 0 of 80 |
| | 200 ms | 7.9 | 41.7 | 65.9 | 0 of 80 |
| claim, note, close, SurrealDB's index compaction off (`SURREAL_INDEX_COMPACTION_INTERVAL=0s`) | none | 7.3 | 12.6 | 13.9 | 0 of 120 |
| | 50 ms | 10.9 | 47.4 | 120 | 0 of 120 |
| | 200 ms | 12.2 | 45.0 | 76.0 | 0 of 120 |

Writes that put no text in an index don't stall, and with the compaction task off nothing does. Claims stall as much as notes and closes when a text write came before them: the stalled write needn't be the one that started the pass. Turning compaction off isn't a fix, because the index's change entries would then pile up without end.

## Where the time goes

**SurrealDB's threads.** Sampling `/proc/<pid>/task/*/stat` every millisecond during the stalls showed one `surrealdb-worker` thread running, never sleeping, for each stall's whole length (0.5 to 0.8 s); its user CPU grew by 59 to 76 ticks (0.59 to 0.76 s). Every other thread was asleep.

**What that worker runs.** `perf record -e task-clock:u -F 999 --call-graph fp --user-callchains` on the `surreal` process (user space only, which `perf_event_paranoid=2` allows for one's own processes), with a probe at 50 ms gaps. Of the 838 samples on the busy worker during an 898 ms stall:

| Frame (inclusive) | Share |
| --- | --- |
| `surrealdb_core::kvs::ds::Datastore::index_compaction_drain`, under `kvs::tasks::Runner::run` | 97.9% |
| `kvs::index::materialise::Materialiser::process_fulltext_compaction` | 83.5% |
| `surrealdb_idx::ft::fulltext::FullTextIndex::prepare_term_docs_compaction_with_limit` | 76.6% |
| the drain's read of its queue (`Transaction::keys`) | 14.3% |
| `surrealkv::snapshot::SnapshotIterator::skip_to_valid_forward` | **88.8%** |

**The mechanism, from SurrealDB 4.0.1's source.**

- A commit that queued an index for compaction notifies the compaction task (`trigger_index_compaction`, `surrealdb/datastore/src/tx.rs`). In Muster's schema that is a commit that wrote to a `FULLTEXT` index: the runs without indexed text started no pass.
- The task waits `INDEX_COMPACTION_TRIGGER_DEBOUNCE`, a fixed 250 ms, and then runs a pass (`spawn_task_drain`, `surrealdb/core/src/kvs/tasks/mod.rs`). `--index-compaction-interval` (5 s by default) sets only the periodic pass; the triggered one has no setting, and `0` turns off both.
- The pass reads the index's change entries (`!tt` and `!tx` keys) from the start of their range and folds them into the posting lists (`prepare_term_docs_compaction_with_limit`, `surrealdb/idx/src/ft/fulltext.rs`). Then it deletes the entries it folded.
- In SurrealKV a delete is a tombstone, dropped only when compaction reaches the last level. The next pass's range read starts at the same place and steps over every tombstone left since. That is `skip_to_valid_forward`. So a pass costs about as much as the deletes accumulated in that range, and the database's history, not its size, sets the stall.
- The pass is `async`, but each range read runs SurrealKV's iterator to its end with nothing to wait on (`keys` and `scan`, `surrealdb/kvs-surrealkv/src/lib.rs`), so a read that steps over many tombstones holds its worker throughout. The pass could yield only between reads, when tokio's cooperative budget runs out on the transaction's lock.

Two things are **not established**. Why no other worker reads `musterd`'s request while one is busy: #101 saw the request sitting unread in SurrealDB's socket. And why back-to-back writes escape it. Neither changes the cause or the mitigation.

## Compaction removes it

`ALTER TABLE ... COMPACT` flushes SurrealKV's log and memtables, merges every table overlapping the range down to the last level, and drops the tombstones (`surrealdb/kvs-surrealkv/src/lib.rs`, `compact`). It runs on a blocking pool, off the async workers.

| Run (fresh copy of N4 each time) | Took | Gap | p95 | max | over 300 ms |
| --- | --- | --- | --- | --- | --- |
| before | | 50 ms | 778 | 878 | 7 of 120 |
| | | 200 ms | 784 | 950 | 30 of 120 |
| `ALTER TABLE note COMPACT; ALTER TABLE task COMPACT;`, as root | 56 s | 50 ms | 66.4 | 97.5 | 0 of 120 |
| | | 200 ms | 162 | 184 | 0 of 120 |
| then `ALTER SYSTEM COMPACT;` | 84 s | 50 ms | 11.5 | 28.7 | 0 of 120 |
| | | 200 ms | 19.4 | 25.7 | 0 of 120 |
| `ALTER DATABASE COMPACT;` alone, as root | 143 s | 50 ms | 11.5 | 31.0 | 0 of 120 |
| | | 200 ms | 34.0 | 68.5 | 0 of 120 |
| the two `ALTER TABLE`s as `musterd` (editor role) | 62 s | none | 11.0 | 13.5 | 0 of 120 |
| | | 50 ms | 65.3 | 104 | 0 of 120 |
| | | 200 ms | 85.2 | 99.8 | 0 of 120 |
| writes **during** that compaction | | 200 ms | 387 | 1,401 | 15 of 210 |

- **The table compaction is enough to end the 0.5 s stalls,** and `musterd`'s own database user may run it: `ALTER TABLE` needs the editor role. The 100 to 180 ms left after it is most likely the compaction queue's own keys (the drain's 14%), which sit outside the tables' ranges; a database or system compaction clears that too, but needs a namespace or root user.
- **Writes during a compaction stall about as they did before it,** with one at 1.4 s.
- **The statement also rewrites the table's definition, unchanged.** On a scratch SurrealDB 4.0.1 with Muster's migrations, both `ALTER TABLE`s run as the editor user left `INFO FOR DB` and `INFO FOR TABLE` as they were, so `musterd`'s schema check still passes, and added nothing to the `task` or `event` change feeds, so the backup's export guard doesn't see them as commits ([#158](https://github.com/aacruzgon/muster/pull/158)'s audit).

**The deletes come back with use.** After the root compactions, a probe at 200 ms gaps, repeated for 6 minutes (about 1,000 writes with text), stayed at a p95 of 17 to 39 ms in eleven windows of twelve. One window had a p95 of 179 ms, with 3 writes over 300 ms. After the `musterd` compaction, 8 clients wrote notes back to back to add churn:

| Notes written since the compaction | Gap | p95 | max | over 300 ms |
| --- | --- | --- | --- | --- |
| 52,572 | 50 ms | 104 | 118 | 0 of 120 |
| | 200 ms | 125 | 190 | 0 of 120 |
| about 83,000 | 50 ms | 167 | 212 | 0 of 120 |
| | 200 ms | 164 | 208 | 0 of 120 |

N4's database, with about 1.1 million writes behind it and never compacted, stalls 0.5 to 0.9 s. #101's fresh seed of 10 projects of 10,000 tasks stalled 65 to 120 ms.

## What Muster can do

The cause is in SurrealDB: a pass that never yields, started after a fixed 250 ms, over a range read from its start through tombstones. Muster can't change the debounce, the pass or SurrealKV's tombstones. It can keep the tombstones few:

1. **Compact the two indexed tables on a schedule,** as `musterd`'s own user: `ALTER TABLE task COMPACT; ALTER TABLE note COMPACT;`. At N4, with a million writes of history, that took 62 s, during which writes stall as they do today. Run where little else runs, it holds the stall near 100 to 200 ms for about 80,000 note writes after it. A daily run at a quiet hour would cover N4's peak of 5 writes a second (about 430,000 writes a day at a constant peak, fewer in practice). **Decision (2026-12-10, [#159](https://github.com/aacruzgon/muster/issues/159)):** implemented as a monthly step at the end of `deploy/backup/archive-events` (driven by `muster-archive.timer`), on its own SurrealDB HTTP connection as `musterd`, sharing `.backup.lock` with `muster-backup` so it never overlaps the hourly export, logging its duration, warning without failing the archive run, and recording `compaction.json` for `muster doctor`'s `compaction` check ([Event retention](../backup-and-recovery.md#event-retention)). Move to daily only if load nears N4.
2. **Upstream.** Worth reporting to SurrealDB with this evidence: the pass doesn't yield (or could run on the blocking pool), the triggered pass has no setting of its own, and the range read starts at the beginning of a range that the pass itself fills with tombstones.

## Where things are

On the PC, `~/scratch/idlewrite` holds the scripts (`svc.sh`, `gapprobe.py`, `threads.py`, `corr.py`, `burst.py`), the symbol build of SurrealDB 4.0.1 (`surreal-4.0.1-symbols`) and the profile (`perf/`). Its data copies were deleted. Every unit and process started for this was stopped.
