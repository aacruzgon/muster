# Gate 0: the completed schema sketch, loaded into SurrealDB 4.0.1

**Verdict: it loads, twice, and every table is `SCHEMAFULL`.** Gate 0 completed the sketch in [the data model](../data-model.md) from [P0.6](p0-6.md)'s `schema.surql`: `IF NOT EXISTS` on every `DEFINE`, the six tables P0.6 found undeclared (`project`, `agent`, `subscription`, `request`, `counter`, `schema_migration`), `note` with P0.6's fields plus `author` and `created_at`, `relates_to` and `duplicates` declared, and `event` with its fields and a task reference. This check loaded it and tried the writes below. Two things changed in the sketch because of it: `project.next_number` is `int`, not `u32`, and a subscription's record id is `[address, project]`, not a random id under a `UNIQUE` index.

## Environment

The PC (`acruzdebian`, Debian 13), `~/.local/opt/surreal-4.0.1/surreal` (`4.0.1 for linux on x86_64`), a scratch server started as `surreal start --user root --pass root-gate-0 --bind 127.0.0.1:18010 surrealkv:/tmp/muster-gate-0/db`, stopped and its directory removed afterwards. Each file was sent as one request to the HTTP `/sql` endpoint as root.

## The sketch, run twice

The sketch exactly as in the data model, in a fresh namespace, then again on the same data:

```
first run:  100 statements, 0 errors
second run: 100 statements, 0 errors
tables: agent, blocks, counter, duplicates, event, note, parent_of, project, relates_to, request, schema_migration, subscription, task
tables not SCHEMAFULL: none
```

## Writes

Abridged; every refusal is the server's text.

| Write | Result |
| --- | --- |
| `project:uwb` with a `remote` repo and a `path` repo | stored |
| a repo with `by: 'ftp'` | refused: ``Expected `'remote' \| 'path'` `` |
| a repo with an undeclared key | refused: `Found field 'repos[0].extra', but no such field exists` |
| the counter and the create in one `BEGIN … COMMIT`, issuing `next_number` and then incrementing it | task `task:['uwb', 1]` created, `next_number` 2 |
| the same, with an empty title | every statement refused, `next_number` still 2: the increment rolled back with the create |
| `next_number = 4294967296` | refused by the `ASSERT` |
| `RELATE task:['uwb', 1]->relates_to->task:['uwb', 1]` | **accepted**: an edge to itself is the core's rule, as P0.6 found for `blocks` |
| a `duplicates` edge with an undeclared field | refused: `Found field 'extra', but no such field exists for table 'duplicates'` |
| an agent of kind `robot` | refused |
| a note without `created_at`, or of kind `gossip` | refused |
| a note on `task:['uwb', 1]`, then `body @1@ 'relay'` | found, with its task |
| an event with a task, `before` and `after` snapshots holding nested objects | stored |
| an event with verb `stolen` | refused |
| a subscription with `notices = ['ready', 'closed', 'ready']` | stored as `['closed', 'ready']` |
| a subscription with a `bogus` notice | refused |
| a `request` with a 64-character hash and a `bytes` body | stored; a 5-character hash is refused |
| `CREATE counter:graph`, then `UPDATE counter:graph SET n += 1` | `n` 0, then 1; `UPSERT counter:graph2 SET n += 1` on no row gives 1 |
| `schema_migration:1` | stored |
| `task:['uwb', NONE]..=['uwb', ..] ORDER BY id`, and `title @1@ 'relay' OR body @2@ 'relay'` | both tasks, in id order |

## What changed the sketch

**`next_number` was `u32`; it is `int`.** With `TYPE u32`, the number the counter issued made the record `task:['uwb', 1u32]`, and `RELATE task:['uwb', 1]->relates_to->…` then failed with `The record 'task:['uwb', 1]' does not exist`. A `u32` and an `int` are different id parts, as P0.1 found for strings and floats. With `TYPE int ASSERT $value >= 1 AND $value <= 4294967295`, the issued number makes `task:['uwb', 1]`.

**A subscription's id is `[address, project]`.** With a random id and `DEFINE INDEX … FIELDS address, project UNIQUE`, a second subscription for the same address and project was refused, but two for the same address with no project (`NONE`, every project) were both stored. With the id `subscription:['mac:x', NONE]`, the second is refused (`Database record … already exists`), and `subscription:['mac:x', project:p2]` is a separate record.

**Not changed, and noted:** `DEFINE FIELD OVERWRITE` on a field of a table with rows is refused at compatibility level 4 unless it says `MIGRATE EXISTING ROWS` (P0.6's C1), which is what [versioning](../versioning.md) asks of a type change anyway.

## The audit's re-run

The audit of Gate 0 (pull request #19) added `event.task_rev` and `event.task_seq`, the event's place in its task's history, and made `event_task` a `UNIQUE` index over `task, task_rev, task_seq` ([data model](../data-model.md)). It loaded that sketch into a fresh scratch 4.0.1 on the PC (port 18019) three times, the third over the rows below, with 102 statements and no error each time, and the sketch as Gate 0 left it twice, with 100 and no error. All thirteen tables were `SCHEMAFULL`, `next_number` read back as `int`, and the subscription's id as `[address, project]`.

| Write | Result |
| --- | --- |
| the counter and the create in one `BEGIN … COMMIT` | `task:['uwb', 1]`, found by that literal id |
| `subscription:['mac:x', NONE]` twice | the second refused (`already exists`); `['mac:x', project:uwb]` stored |
| two events with no task | both stored: the `UNIQUE` index doesn't compare `NONE` |
| two events of `task:['uwb', 1]` at `task_rev` 1, `task_seq` 0 | the second refused: `Database index event_task already contains [task:['uwb', 1], 1u32, 0u16]` |
| `task_seq = 70000` | refused: ``Expected `none \| u16` `` |
| events at (10, 0), (9, 1), (9, 0) and (1, 0), all with one `at`, then `WHERE task = … ORDER BY task_rev, task_seq` | (1, 0), (9, 0), (9, 1), (10, 0), read as an `IndexScan` of `event_task` |

## Not checked

- `surreal export` and `surreal import` of this sketch (P0.3's audit ran them on P0.6's schema).
- The Rust SDK: the writes went through `/sql`.
- Concurrent writers (P0.4, P0.5).
