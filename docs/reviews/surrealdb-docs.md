# SurrealDB documentation review of the design (R0)

The design rests on SurrealDB 4.0.1, its upgrade notes, its source and six Phase 0 spikes, but until now it cited one page of the official manual ([Sources](../sources.md)). This review reads the manual against every SurrealDB claim in `docs/`, the ADRs, the spikes and their audits, `schema/` and `crates/muster-store/` (on `main`, and on `agent/s1` at `1201c47`, PR #32), and tests on 4.0.1 wherever the manual and the design disagree or the manual is unclear.

**Result:** 2 must-fix findings, 7 design questions, 22 notes, and 38 groups of claims confirmed. The must-fix findings: the `EDITOR` role that `musterd` signs in as can redefine and drop every table (S1's audit was right, and it goes further than defining tables), and a restore onto an empty data directory has no root user to import with unless the SurrealDB unit creates one.

## How this was done

- **The manual.** surrealdb.com/docs is built from [`surrealdb/docs.surrealdb.com`](https://github.com/surrealdb/docs.surrealdb.com); this review read its sources at commit `173c37cb` (2026-11-24), each page at the URL `https://surrealdb.com/docs/<path>` for `src/content/<path>.mdx` (`/docs/surrealql/...` redirects there). The manual describes the 4.0 series: 191 sections are marked `Since v4.0.0`, one `v4.0.1`, none later, so nothing below describes a release newer than 4.0.1. Where a page also describes 3.x behaviour, that is said where it matters. Quotes are trimmed, never reworded inside quotation marks.
- **The Rust SDK.** [docs.rs/surrealdb/4.0.1](https://docs.rs/surrealdb/4.0.1/surrealdb/) for `Config`, `Transaction`, `Error` and `Surreal`, beside the manual's Rust pages.
- **Tests.** On the PC (`acruzdebian`, 16 cores, 62 GB), with `~/.local/opt/surreal-4.0.1/surreal` (`4.0.1 for linux on x86_64`). A Python 3.13 script, standard library only, started each scratch server with `surreal start surrealkv:/tmp/muster-r0-<pid>/<name> --bind 127.0.0.1:183NN` (ports 18300–18361), signed in through `/signin` and sent SurrealQL to `/sql` with a bearer token, ran the `surreal export` and `surreal import` CLIs, stopped every server by its pid and removed its directory. Each test set up `muster/main`, the three users exactly as [Security](../security.md#surrealdb-credentials) defines them, and S1's `schema/migrations/0001_init.surql` (from `agent/s1`) as `muster_admin`: 98 statements, 0 errors every time. Outputs below are trimmed. Nothing outside the scratch servers was touched.

## Summary

| Id | Verdict | Finding | Affects |
| --- | --- | --- | --- |
| [M1](#m1-the-editor-role-can-redefine-and-drop-every-table) | must-fix | `musterd` (`EDITOR`) can define, alter and remove tables, fields, indexes, events and analyzers, `REMOVE TABLE task` included | S1, D3, D5, O1, B1 |
| [M2](#m2-a-fresh-data-directory-has-no-root-user) | must-fix | A restore starts SurrealDB on an empty directory, which has no root user unless the unit passes initial credentials | O1, B2, D5 |
| [Q1](#q1-select--for-update-instead-of-the-dependants-rev-bumps) | design question | `SELECT ... FOR UPDATE` (3.3+), on both sides, could replace the reopen, block and defer bumps of every dependant's `rev` | S4, S5, T2 |
| [Q2](#q2-a-strict-database) | design question | `DEFINE DATABASE main STRICT` refuses writes to undefined tables, which would have caught P0.2's and P0.6's silent schemaless tables | S1, D5, B1 |
| [Q3](#q3-database-level-guards-for-events-and-tasks) | design question | Synchronous `DEFINE EVENT`s can refuse an update or delete of an event and a delete of a task, even from `musterd` | S1, B3 |
| [Q4](#q4-what-a-multi-word-search-matches) | design question | `@@` needs every word in one field, so words split between title and body match nothing | S6, C2 |
| [Q5](#q5-migrations-while-musterd-is-running) | design question | `cargo xtask deploy` migrates while the old `musterd` still writes; 4.0 index builds make those writes wait or conflict | D5, O1 |
| [Q6](#q6-surrealkvs-memory-defaults-and-n9) | design question | On the PC, SurrealKV's defaults are a 32.6 GB block cache and a 1 GiB memtable, against N9's 1 GB | O1 |
| [Q7](#q7-timeouts-on-musterds-connection) | design question | Neither the server nor the store sets a query or transaction timeout; over `ws://`, only the store's own timeout bounds a client-side transaction | S1, D3 |

Notes N1–N22 and the confirmed claims follow the design questions. Lines that begin "audit:", and N22, were added by the audit of PR #35, which reran the tests independently.

## Must-fix

### M1. The `EDITOR` role can redefine and drop every table

**The design.** [`docs/security.md:22`](../security.md): "`musterd` connects as a database-level user with the editor role on `muster/main` ... It can't touch other namespaces or define users." Schema changes are `muster_admin`'s ([`docs/security.md:18`](../security.md), [`docs/cli-and-api.md:53`](../cli-and-api.md), roadmap D5), and the docs nowhere say `musterd` could change the schema. S1's PR body (#32) found that "a database `EDITOR` can define tables".

**The manual.** [DEFINE USER, Roles](https://surrealdb.com/docs/reference/query-language/statements/define/user#roles): `EDITOR` "can view and edit any resource on the user's level or below, but not users or token (IAM) resources. It also grants full permissions for child resources that support the `PERMISSIONS` clause (tables, fields, etc.)", and "a role applies to every table at the level the user is defined on, and cannot be limited to particular tables". [DEFINE TABLE](https://surrealdb.com/docs/reference/query-language/statements/define/table#requirements), [DEFINE FIELD](https://surrealdb.com/docs/reference/query-language/statements/define/field#requirements) and [DEFINE EVENT](https://surrealdb.com/docs/reference/query-language/statements/define/event#requirements) each need "a root owner or editor, namespace owner or editor, or database owner or editor". So table and field `PERMISSIONS` can't restrain `musterd` either: they bind record users, and the role grants a system user full permissions over them.

**What 4.0.1 did.** As `musterd`, on a database loaded with `0001_init.surql`:

```
OK   DEFINE TABLE editor_made SCHEMALESS
OK   DEFINE FIELD sneaky ON task TYPE option<string>
OK   ALTER FIELD title ON task DROP ASSERT
OK   DEFINE INDEX editor_idx ON task FIELDS kind
OK   DEFINE EVENT editor_ev ON task WHEN $event = 'DELETE' THEN { CREATE counter:boom }
OK   DEFINE ANALYZER editor_an TOKENIZERS blank
OK   DEFINE FUNCTION fn::editor_fn() { RETURN 1 }
OK   DEFINE PARAM $editor_param VALUE 1
ERR  DEFINE ACCESS editor_acc ON DATABASE TYPE JWT ...     -> IAM error: Not enough permissions to perform this action
ERR  DEFINE USER editor_user ON DATABASE PASSWORD 'x' ...  -> IAM error: Not enough permissions to perform this action
OK   REMOVE INDEX editor_idx ON task
OK   REMOVE TABLE task
ERR  DEFINE DATABASE other                                 -> IAM error: Not enough permissions to perform this action
ERR  REMOVE DATABASE main                                  -> IAM error: Not enough permissions to perform this action
tables after the editor ran: agent, blocks, counter, duplicates, event, note, parent_of, project, relates_to, request, schema_migration, subscription
```

`REMOVE TABLE task` removed the table with its records. `muster_backup` (`VIEWER`) was refused every `DEFINE`, `ALTER` and `REMOVE`, and could run `INFO FOR DB` and `SHOW CHANGES`.

**Verdict: must-fix.** The sentence in Security is true but leaves out what matters: a bug in `musterd`, or anything that can make it send SurrealQL, can rewrite or drop the schema and every record, and the only recovery is the last hourly export (N6). No finer system role exists. The options, for a decision:

1. **Say so and guard it in the store** (smallest): Security states what the editor can do; a store test checks that no query text in `muster-store` contains `DEFINE`, `ALTER` or `REMOVE` (as [Testing](../testing.md) already does for `DELETE` on `task`); and `musterd` compares `INFO FOR DB` with the schema it expects at startup and in `muster doctor`, failing on drift.
2. **A record-access identity for `musterd`**, with table `PERMISSIONS` granting what it needs: record users can't define or remove anything. But `--deny-arbitrary-query guest,record` ([`docs/security.md:31`](../security.md)) would refuse its queries, every query would evaluate permissions, and `SHOW CHANGES` refuses record users ("A record user who runs `SHOW CHANGES` gets the error `IAM error: Not enough permissions`", [SHOW](https://surrealdb.com/docs/reference/query-language/statements/show#requirements)), so the notifier would need a second, `VIEWER` login. Untested here.

Option 1 is recommended. **Affects:** S1 (the store test), D3 (the startup schema check), D5 (`define-users`), O1 (doctor's check), B1 (the export as the recovery), and `docs/security.md`.

### M2. A fresh data directory has no root user

**The design.** Restore step 3 starts `muster-surreal` "again on the empty directory, which `StateDirectory=` recreates", and step 4 imports "as root" ([`docs/backup-and-recovery.md:27-28`](../backup-and-recovery.md)); step 5 defines the users "as root". "The root password lives in `/etc/muster/root.pass` ... and is needed only for setup and restores" ([`docs/security.md:21`](../security.md)). Neither Security nor [Operations](../operations.md#services-on-the-pc) says how the server learns the root password, and setup has the same need.

**The manual.** [surreal db start](https://surrealdb.com/docs/reference/cli/db/commands/start): `--username` is "the username for the initial database root user, applied only if no other root user exists" (env `SURREAL_USER`; `--password` likewise, `SURREAL_PASS`), and "if you are starting a new instance, the user credentials you use to run the `start` command will define a new root user with the `OWNER` role".

**What 4.0.1 did.** Two empty directories, root signing in through `/signin`:

```
no-credentials:  root signin HTTP 401 "Your authentication details are invalid"; nothing in the log
env-credentials (SURREAL_USER, SURREAL_PASS): root signin 200
  INFO surrealdb::core::kvs::ds: Credentials were provided, and no root users were found. The root user 'root' will be created
```

**Verdict: must-fix.** Started without credentials, the restored server accepts no sign-in at all, and steps 4 and 5 can't run. The unit must give the initial root credentials on every start, read from `/etc/muster/root.pass`: through the environment (an `EnvironmentFile=` the unit reads as root, or `LoadCredential=` and a small wrapper), never `--password` in `ExecStart=`, where any local user can read it in `/proc/<pid>/cmdline`. They are ignored once a root user exists, so they are harmless on a normal start. **Affects:** O1 (the unit), B2 (the runbook), D5 (`define-users` signs in as root).

## Design questions

### Q1. `SELECT ... FOR UPDATE` instead of the dependants' `rev` bumps

**The design.** "Reopening, blocking or deferring a task bumps `rev` on each direct dependant and child, so each conflicts with a claim of any of them" ([`docs/concurrency.md:22`](../concurrency.md)); P0.5 showed each bump is load-bearing.

**The manual.** [Transactions, Locked reads with `FOR UPDATE`](https://surrealdb.com/docs/learn/querying/concepts-and-guides/transactions#locked-reads-with-for-update) (since 3.3.0): "The `FOR UPDATE` clause on `SELECT` enrols a record that the transaction only reads into the same commit-time conflict check that already covers writes." It takes "record ids only", is refused in a read-only transaction, and "because `FOR UPDATE` cannot register a predicate, an invariant that depends on a set of records rather than on named ones needs ... a record that stands in for the set, such as a counter", which is what `counter:graph` is.

**What 4.0.1 did.** A claim of `t:b` reads its blocker `t:a` (closed), sleeps 800 ms, and claims; 300 ms in, another request reopens `t:a`:

```
plain read (control): claim's COMMIT OK; afterwards t:a open, t:b in_progress   <- the write skew
FOR UPDATE:           claim's COMMIT ERR "Transaction conflict: Transaction write conflict. This transaction can be retried"; t:b open
BEGIN READ ONLY; SELECT * FROM ONLY t:a FOR UPDATE   -> ERR "Couldn't write to a read only transaction"
SELECT * FROM t WHERE status = 'open' FOR UPDATE     -> ERR "SELECT ... FOR UPDATE requires record ids as targets"
```

**Verdict: design question.** A claim that reads each blocker and the parent `FOR UPDATE` conflicts with a reopen, block or defer of any of them that commits first. In the other order it doesn't: a reopen that began before the claim and commits after it succeeds, and its snapshot showed the dependant still `open`, so the rule that "a task already in progress when a blocker reopens keeps its claim, and the orchestrator is told" ([`docs/concurrency.md:22`](../concurrency.md)) would lose the notice. The transition must therefore also read each dependant and child `FOR UPDATE`, which it already reads to find them. With both sides locked, those transitions would stop writing every dependant (fewer conflicts, no `rev` bumps without an event, no change-feed entries for untouched tasks). It doesn't cover a new edge: the claim finds its blockers through a predicate over `blocks`, so `link a blocks b` must still bump `b`. The bumps are proven at P0.5's scale and `FOR UPDATE` isn't; T2's controls would have to show it the same way, in both commit orders. **Affects:** S4, S5, T2, `docs/concurrency.md`.

audit: rerun on 4.0.1 with `t:a` closed, `t:b` open, two runs per case. The claim reads `t:a` and writes `t:b`, and the reopen writes `t:a`. One transaction sleeps 800 ms, and the other starts 300 ms in and commits first:

```
plain read,              reopen commits first: both commit; t:a open, t:b in_progress   <- the write skew
plain read,              claim commits first:  both commit; t:a open, t:b in_progress
claim FOR UPDATE,        reopen commits first: claim ERR "Transaction write conflict"; t:b open
claim FOR UPDATE,        claim commits first:  both commit; t:a open, t:b in_progress   <- the reopen saw t:b open
both FOR UPDATE,         reopen commits first: claim ERR "Transaction write conflict"; t:b open
both FOR UPDATE,         claim commits first:  reopen ERR "Transaction write conflict"; t:a closed, t:b in_progress
("both": the reopen also reads t:b FOR UPDATE)
```

### Q2. A `STRICT` database

**The design.** "Every table the store reads is defined" ([`docs/concurrency.md:60`](../concurrency.md)) and "all `SCHEMAFULL`" ([`docs/data-model.md:3`](../data-model.md)). P0.2 and P0.6 found that a `DEFINE INDEX` or `RELATE` on an undeclared table silently creates it `SCHEMALESS`; a misspelled table in a future write would do the same.

**The manual.** [DEFINE DATABASE, `STRICT`](https://surrealdb.com/docs/reference/query-language/statements/define/database#defining-a-strict-database): "A strict database is one that does not allow a resource to be used unless it has already been defined." [Backups](https://surrealdb.com/docs/operate/self-hosted/backups-and-recovery#what-a-dump-does-not-restore): such a database "is exported with a `DEFINE DATABASE OVERWRITE` statement ... That statement needs a namespace or root user".

**What 4.0.1 did.** `DEFINE DATABASE main STRICT`, then `0001_init.surql` as `muster_admin`: 98 statements, 0 errors. Then:

```
CREATE tsak:1 SET x = 1                                  -> ERR "The table 'tsak' does not exist"
DEFINE INDEX ghost_idx ON ghost FIELDS body              -> ERR "The table 'ghost' does not exist"
RELATE task:['uwb', 1]->blcoks->task:['uwb', 2]          -> ERR "The table 'blcoks' does not exist"
viewer export: exit 0; it carries "DEFINE DATABASE OVERWRITE $session.db STRICT COMPATIBILITY 4;"
surreal import of it as root into a fresh server: exit 0, compatibility 4, STRICT kept
```

**Verdict: design question.** It costs one keyword at setup and catches the class of mistake two spikes found. The restore already imports as root, so the `OVERWRITE` line changes nothing there; `muster_admin` alone could no longer import such a dump cleanly. **Affects:** S1 or D5 (whoever defines the database), B1, `docs/data-model.md`.

audit: rerun with the design's export command (`--users false`). The misspelled `CREATE`, `DEFINE INDEX` and `RELATE` were refused, as was `SELECT * FROM nosuch`. The viewer's export carried `DEFINE DATABASE OVERWRITE $session.db STRICT COMPATIBILITY 4`, and root imported it into a fresh server with exit 0, 2 of 2 tasks and `STRICT` kept. As `muster_admin`, the import refused the `OVERWRITE` line with `IAM error: Not enough permissions` and exited 1, but still imported the rest (N2). An export with `--database-definition false` leaves the line out, and `muster_admin` then imported it with exit 0. A `STRICT` database doesn't stop `musterd` defining a table of its own (`DEFINE TABLE ed_new` succeeded: M1).

### Q3. Database-level guards for events and tasks

**The design.** "Events are written only, never updated" and "No task is ever deleted" are rules of the store's code and tests ([`docs/data-model.md:170`](../data-model.md), [`:30`](../data-model.md)).

**The manual.** [DEFINE EVENT](https://surrealdb.com/docs/reference/query-language/statements/define/event#async-events): a synchronous event "runs inside transaction 1 ... so if the event fails the write rolls back too". [Export, `OPTION IMPORT`](https://surrealdb.com/docs/reference/cli/db/commands/export#option-import-keyword): an import disables events.

**What 4.0.1 did.** As `muster_admin`, `DEFINE EVENT append_only ON event WHEN $event != 'CREATE' THEN { THROW 'events are append-only' }` and `DEFINE EVENT no_task_delete ON task WHEN $event = 'DELETE' THEN { THROW 'tasks are never deleted' }`; then as `musterd`:

```
CREATE event:e1 ...           -> OK
UPDATE event:e1 SET verb = .. -> ERR "Error while processing event append_only: An error occurred: events are append-only"
DELETE event:e1               -> ERR (the same)
DELETE task:['uwb', 1]        -> ERR "Error while processing event no_task_delete: ... tasks are never deleted"
REMOVE EVENT append_only ON event -> OK   (M1: the editor can remove the guard)
```

**Verdict: design question.** It turns two code rules into database rules that hold against a bug, not against M1's worst case. B3's monthly job deletes old events, so the guard would need to allow that (`WHEN $event = 'UPDATE' OR ($event = 'DELETE' AND $before.at > time::now() - 365d)`) or the job would remove and redefine it (that condition is untested). Each event costs a little on every write. **Affects:** S1 (the schema), B3.

audit: the archive exception works as written. Defined as `muster_admin`:

```
DEFINE EVENT append_only ON event
  WHEN $event = 'UPDATE' OR ($event = 'DELETE' AND $before.at > time::now() - 365d)
  THEN { THROW 'events are append-only' };
```

`INFO FOR TABLE` reads it back with `- 1y`. Then, as `musterd`:

```
UPDATE event:new SET ..., UPSERT, INSERT ... ON DUPLICATE KEY UPDATE, UPDATE ... MERGE -> ERR "events are append-only"
UPDATE of an event 400 days old                                                     -> ERR (UPDATE is always refused)
DELETE of an event at now, now - 364d, now + 1d                                     -> ERR
DELETE of an event at now - 366d (also inside BEGIN ... COMMIT)                     -> OK
DELETE event WHERE at < time::now() - 365d   (the archive job's delete)             -> OK, every old event gone
DELETE event   (old and new together)                                               -> ERR, nothing deleted
DELETE task:['uwb', 1] with no_task_delete                                          -> ERR; inside BEGIN, the COMMIT fails
```

`event.at` is `musterd`'s clock, and `time::now()` is SurrealDB's. Both run on the PC. The job computes its cut-off before the guard evaluates `time::now()`, so every event the job selects is also older than the guard's cut-off. The guard's cut-off must not be later than the job's: with 365 days in both, it isn't.

### Q4. What a multi-word search matches

**The design.** `muster search TEXT` asks `title @1@ $q OR body @2@ $q` and the notes' index ([`docs/data-model.md:154-159`](../data-model.md), [`docs/cli-and-api.md:43-45`](../cli-and-api.md)); the docs don't say whether several words must all match, or where.

**The manual.** [Operators, matches](https://surrealdb.com/docs/reference/query-language/language-primitives/operators): `@AND@` and `@OR@` exist "so a single string to be compared against", and its examples treat `text @@ "personal note"` as needing both words. [Full-text index](https://surrealdb.com/docs/reference/query-language/statements/define/indexes#full-text-search-fulltext-index): "a full-text search index can only be used on one field at a time."

**What 4.0.1 did.** Three tasks; `$q = 'relay outage'`:

```
task 1: title 'Relay restart', body 'after the outage'
task 2: title 'Relay outage',  body 'nothing'
task 3: title 'other',         body 'relay outage notes'
title @1@ $q OR body @2@ $q  -> task 2 (title score 1.34, body 0), task 3 (title 0, body 1.30); task 1 not found
title @AND@ 'relay outage'   -> task 2
title @OR@ 'relay outage'    -> tasks 1 and 2
```

**Verdict: design question.** Every word must be in the same field, so a task whose words are split between its title and its body, or between its body and a note, is not a hit. Decide what `muster search` means by several words (all of them in one field, as now; any of them, with `@OR@` and ranked by score; or all of them anywhere, by intersecting per-word hits in Rust) and write it into the CLI doc. 4.0's BM25 scores every match above zero ([scoring and ranking](https://surrealdb.com/docs/learn/data-models/full-text-search/scoring-and-ranking#how-common-terms-are-weighted)), and the test shows `search::score(n)` is `0` for the field that didn't match, which S6's "where it matched" can use. **Affects:** S6, C2, `docs/cli-and-api.md`.

### Q5. Migrations while `musterd` is running

**The design.** "`cargo xtask deploy` ... runs `musterd admin migrate` there, restarts `musterd`" ([`docs/operations.md:90`](../operations.md)), so the old `musterd` serves agents while the schema changes.

**The manual.** [Transactions, write conflicts and retries](https://surrealdb.com/docs/learn/querying/concepts-and-guides/transactions#write-conflicts-and-retries): "Defining or rebuilding an index can also cause a retryable conflict ... a build waits for the write transactions that began before the index was defined or rebuilt, for up to 60 seconds", and while a transaction that defined an index is open, "writes to that table from other sessions on the same node wait for it to end, for at most 60 seconds". [3.x to 4.0](https://surrealdb.com/docs/operate/upgrading/3x-to-4x#a-blocking-define-index-commits-before-its-build): a `DEFINE INDEX` run as a statement of its own "now commits and then waits for its build, instead of holding one transaction open for the whole build", but "while a transaction that has built a new index inside itself is open, such as a `DEFINE INDEX` inside `BEGIN ... COMMIT` or a `DEFINE INDEX OVERWRITE` that replaces an index, writes to the table from other sessions on the same node wait for it, for at most 60 seconds". [DEFINE FIELD, while a migration runs](https://surrealdb.com/docs/reference/query-language/statements/define/field#while-a-migration-runs): a write that conflicts with the rewrite job's batch "fails with a retryable error".

**Not tested.** It is the manual's own statement, and P0.6 ran migrations with no concurrent writer.

**Verdict: design question.** A new index defined in a request of its own, as [`docs/versioning.md:29`](../versioning.md) requires, commits first and doesn't hold writers. But a `DEFINE INDEX OVERWRITE` that replaces an index holds `musterd`'s writes to that table while it builds. With a 200 ms retry budget, agents then get exit 5, or exit 6 if a write waits longer than the CLI's 3 s. Meanwhile the old binary keeps writing rows the new schema may refuse until the restart. Stopping `musterd` for the migration (stop, migrate, start, `/readyz`) makes a deploy a short, clean outage instead; building new indexes `CONCURRENTLY` is the other way. **Affects:** O1 (`cargo xtask deploy`), D5 (`migrate`), `docs/versioning.md`.

### Q6. SurrealKV's memory defaults and N9

**The design.** N9: "Server under 1 GB of RAM at the scale in N4" ([`docs/requirements.md:37`](../requirements.md)). The unit's text ([`docs/operations.md:13`](../operations.md)) sets no memory limit or cache size.

**The manual.** [Environment variables](https://surrealdb.com/docs/reference/cli/db/environment-variables#surrealkv-environment-variables): `SURREAL_SURREALKV_BLOCK_CACHE_CAPACITY` defaults to the "greater of ((system memory / 2) - 1 GiB) and 16MiB", and `SURREAL_SURREALKV_MAX_MEMTABLE_SIZE` to "1 GiB below 64 GiB". [3.x to 4.0, Configuration](https://surrealdb.com/docs/operate/upgrading/3x-to-4x#configuration): "Memory-sized defaults, such as the SurrealKV block cache, follow the tightest memory limit of the cgroup the process runs in, including a systemd unit's `MemoryMax`." [start](https://surrealdb.com/docs/reference/cli/db/commands/start#storage-engine-settings): `?block_cache_capacity=...&max_memtable_size=...` on the path sets them too.

**What 4.0.1 did.** A plain `surreal start` on the PC logged `Setting max memtable size: 1073741824` and `Setting block cache capacity: 32602456064`; resident memory was 75 to 259 MB just after start.

**Verdict: design question.** The memtable alone may reach 1 GiB before it flushes, and the cache can grow to the data's size, so nothing in the design holds N9 today. Choose `MemoryMax=` on `muster-surreal` (which also sizes the caches) or explicit path settings, and measure it in Phase 4's load test. **Affects:** O1.

audit: `MemoryMax=` does shrink both defaults on 4.0.1. Tested on the PC with `systemd-run --user --scope -p MemoryMax=...` (the process's cgroup showed the scope, and `memory.max` the limit):

```
no limit (62 GB host):  max memtable 1073741824 (1 GiB)  block cache 32602456064 (30.4 GiB)
MemoryMax=768M:         max memtable   67108864 (64 MiB) block cache    16777216 (16 MiB)
MemoryMax=2G:           max memtable  134217728 (128 MiB) block cache   16777216 (16 MiB)
?block_cache_capacity=67108864&max_memtable_size=33554432 on the path, or the two
SURREAL_SURREALKV_* variables:  memtable 32 MiB, cache 64 MiB
```

These follow the manual's table: the memtable is 64 MiB below 1 GiB and 128 MiB below 4 GiB, and the cache is `max(limit / 2 - 1 GiB, 16 MiB)`. So any limit up to 2 GiB leaves the block cache at its 16 MiB floor. Resident memory just after start was about 250 MB in every case. For N9, set `MemoryMax=` as the hard bound and the two sizes explicitly (on the path or in the unit's environment), so the cache isn't left at its floor by accident.

### Q7. Timeouts on `musterd`'s connection

**The design.** Writes retry conflicts within 200 ms and the CLI gives up after 3 s ([`docs/concurrency.md:64-69`](../concurrency.md)), but nothing bounds how long `musterd` waits for SurrealDB. S1's `Connection::open` ([`crates/muster-store/src/surreal.rs:518-553` on `agent/s1`](https://github.com/aacruzgon/muster/blob/agent/s1/crates/muster-store/src/surreal.rs)) connects with no `Config`.

**The manual.** [Environment variables](https://surrealdb.com/docs/reference/cli/db/environment-variables): `SURREAL_QUERY_TIMEOUT` and `SURREAL_TRANSACTION_TIMEOUT` both default to none, and "the `begin`, `commit` and `cancel` RPC methods are exempt" from the query timeout. The SDK's [`Config`](https://docs.rs/surrealdb/4.0.1/surrealdb/opt/struct.Config.html) has `query_timeout` and `transaction_timeout` ("Maximum time a transaction may stay open for", [new()](https://surrealdb.com/docs/reference/rust/methods/new)); neither page says whether they bind a remote `ws://` connection or only an embedded engine.

**Verdict: design question.** A SurrealDB that stops answering (P0.4 saw a stop hang; every commit also waits for its disk sync, N4) holds a `musterd` task and, for a transaction, an open server-side transaction, with no limit; the reaper and the notifier would stall the same way. Decide a per-call timeout in the store: a `tokio::time::timeout` around each transaction, cancelling on expiry. The audit below shows that this is the only bound on a client-side transaction. A server-side `--query-timeout` is a second bound on each statement. **Affects:** S1, D3.

audit: tested with a small Rust program on the PC, using `surrealdb = "=4.0.1"` with `protocol-ws` only, as the workspace has it, over `ws://`, and timeouts of 1 s:

```
                                          no flags,     no flags,      server             server
                                          no Config     Config 1 s     --query-timeout 1s --transaction-timeout 1s
query "sleep(3s)"                         OK 3.0 s      OK 3.0 s       ERR 1.0 s          ERR 1.0 s
query "BEGIN; sleep(3s); CREATE; COMMIT"  OK 3.0 s      OK 3.0 s       ERR 1.0 s          ERR 1.0 s
SDK begin(), client idle 3 s, CREATE,     committed     committed      committed 3.0 s    committed 3.0 s
  commit()
SDK begin(), "sleep(3s); CREATE",         committed     committed      ERR 1.0 s          committed 3.0 s
  commit()
```

- **The SDK's `Config` timeouts don't apply over `ws://`.** In the 4.0.1 crate's source, only the local engines (`engine/local/mod.rs`) and gRPC (`engine/remote/grpc.rs`) read `query_timeout` and `transaction_timeout`, and the WebSocket engine never does.
- **`--transaction-timeout` is real on 4.0.1** (`surreal start --help`, env `SURREAL_TRANSACTION_TIMEOUT`). It bounds a query's own transaction and a `BEGIN ... COMMIT` sent as one query. It doesn't bound a client-side transaction opened with the SDK's `begin()`, idle or busy, despite the manual's "any single transaction", so it wouldn't bound `muster-store`'s transactions.
- **`--query-timeout` bounds each call inside a client-side transaction,** as the manual says, but not the idle time between calls.
- **An export isn't cut by it:** a 108 MB viewer export took 0.88 s under `--query-timeout 250ms` and exited 0.
- **An index build is, by the manual:** "the query timeout, the transaction timeout and cancelling the query stop the wait" ([3.x to 4.0](https://surrealdb.com/docs/operate/upgrading/3x-to-4x#a-blocking-define-index-commits-before-its-build)). So a server-wide value must leave room for a migration's index builds.

## Notes

- **N1. An export is one snapshot (tested; the manual is silent).** Four writers each committed a task's `rev` bump with the event that records it, as Muster does, while `muster_backup` ran `surreal export` five times (60,000 to 67,000 events, 0.3 to 1.1 s each, 8,483 commits and 15,633 conflicts in all). Each export, imported into a scratch namespace, had 0 tasks whose `rev` differed from their newest event's `task_rev`; a control that bumped one restored task's `rev` found 1. The export orders `event` before `task`, so a non-snapshot export would have shown mismatches. Nothing in [export](https://surrealdb.com/docs/reference/cli/db/commands/export) or [Backups](https://surrealdb.com/docs/operate/self-hosted/backups-and-recovery) promises it, so B1's restore test is the check that keeps it true. **Affects:** B1.
- **N2. An import applies statement by statement, and keeps going after a failure.** [import](https://surrealdb.com/docs/reference/cli/db/commands/import#size-limits-and-partial-imports): "each statement commits as it goes ... A statement that fails does not stop the import ... the command logs the failure and exits with code `1`"; `/import` answers `422` from 3.3.1. Restore step 4 ([`docs/backup-and-recovery.md:28`](../backup-and-recovery.md)) and `restore-test` should treat any non-zero exit as a failed restore and start again on an empty directory, not carry on to `verify`. **Affects:** B1, B2, D5.
- **N3. An import writes nothing to the change feed (tested).** After `surreal import` of an export holding two tasks, `SHOW CHANGES FOR TABLE task SINCE 0` returned one entry, the table's `define_table`, stamped at the import's time; the export holds the tables' `CHANGEFEED 4w2d` clauses but no feed. That confirms restore step 7's reasoning (the old feed is gone; start at the clock). One consequence the step doesn't state: `expire-all --direct` runs before `musterd` starts, so the notifier, starting at the clock, never sends its `expired` notices. **Affects:** R4, B2.
- **N4. With `sync=every`, a commit is visible only once it is on disk.** [start](https://surrealdb.com/docs/reference/cli/db/commands/start#supported-parameters-for-surrealkv-1): "With `sync=every`, a commit becomes visible to other transactions only once it is durable on disk" (the default; the log said `Sync mode: every transaction commit`). It confirms N5, and it means the fsync is inside ADR 0004's stamp-to-visible time, which P0.4 measured on tmpfs; R4's measurement on the PC's disk ([`docs/roadmap.md:67`](../roadmap.md)) is necessary, not a formality. **Affects:** R4.
- **N5. The manual promises more about versionstamps than 4.0.1 keeps.** [SHOW](https://surrealdb.com/docs/reference/query-language/statements/show): "Versionstamps monotonically increase." P0.4's audit found a clock step back followed by a restart mints lower stamps (`LAST_TIMESTAMP` is per process). Keep ADR 0004's clock guard; don't cite the manual for monotonicity. **Affects:** R4, ADR 0004.
- **N6. The manual contradicts itself on scan order; the design follows the right page.** [Record IDs, sort order](https://surrealdb.com/docs/reference/query-language/language-primitives/data-types/record-ids#sort-order-of-record-ids): "a query that reads a whole table returns them in that order"; [3.x to 4.0, results without `ORDER BY`](https://surrealdb.com/docs/operate/upgrading/3x-to-4x#results-without-order-by): "a statement without `ORDER BY` returns its records in no particular order ... A `LIMIT` or `START` without `ORDER BY` returns some of the matching records, not the first ones". P0.1 agrees with the second, and [`docs/data-model.md:29`](../data-model.md)'s rule stands. **Affects:** S2.
- **N7. A `TYPE` on `id` refuses strings, not floats (tested).** [DEFINE FIELD, a `TYPE` for the `id` field](https://surrealdb.com/docs/reference/query-language/statements/define/field#defining-a-type-for-the-id-field) (4.0 adds per-part definitions and names). With `DEFINE FIELD id ON task TYPE [string, int]`, `task:['uwb', '17']` and `task:['uwb', 3, 'x']` were refused, but `task:['uwb', 17.0]` was stored as `17f` and `task:['uwb', 2u32]` as `2u32`. It can't replace [`docs/data-model.md:30`](../data-model.md)'s rule or its test; it could be added to catch strings. **Affects:** S1, S3.
- **N8. `/mcp` is on by default.** [Capabilities, MCP tools](https://surrealdb.com/docs/learn/security/authorization/capabilities#mcp-tools): `surreal db start` serves an MCP server at `/mcp`, "every tool is allowed by default". Tested with Muster's flags: an unauthenticated MCP session initialised (200) and listed its tools, and `tools/call query` got `Capabilities denied this query for the current subject`, because `--deny-arbitrary-query guest,record` covers it. `--deny-http mcp,graphql,gql,key,signup,api,bucket` would close surfaces Muster never uses; the `export`, `import` and `sql` routes and the WebSocket `/rpc` stay. **Affects:** O1. audit: the MCP server lists 14 tools (`create`, `delete`, `info`, `insert`, `query`, `select`, `update`, `upsert`, `use` and others). An unauthenticated session's `info`, `select`, `create` and `delete` were refused with the same capabilities error, `use` with `Not allowed to switch namespace/database`, and no record changed. With `--deny-http=mcp,...` (the `=` is needed before a value list ahead of the path), `/mcp` answered 403.
- **N9. Outside `BEGIN`, 4.0 retries a conflicting statement itself.** [Transactions](https://surrealdb.com/docs/learn/querying/concepts-and-guides/transactions#write-conflicts-and-retries): "up to 10 attempts ... The server does not run a statement again when it is part of a `BEGIN` ... `COMMIT` block". Muster's transactions still retry in the store; S1's migration runner, which sends statements outside any transaction, benefits. **Affects:** S1.
- **N10. A dropped `Transaction` rolls back in the background.** [Rust, transactions](https://surrealdb.com/docs/reference/rust/concepts/transactions) and [docs.rs `Transaction`](https://docs.rs/surrealdb/4.0.1/surrealdb/method/struct.Transaction.html): "Dropping a transaction without doing either rolls it back, on a task the drop cannot await ... Call `cancel` to wait for it." S1's loop cancels explicitly, which is the right choice. **Affects:** S1.
- **N11. The WebSocket's limits fit Muster's scale.** [Environment variables, WebSocket](https://surrealdb.com/docs/reference/cli/db/environment-variables#websocket-config): 64 open client transactions per attached session (and on the default session), and `SURREAL_WEBSOCKET_MAX_ATTACHED_SESSIONS` 256 per connection; each `clone()` is an attached session ([Rust, multiple sessions](https://surrealdb.com/docs/reference/rust/concepts/multiple-sessions)). So one store connection carries at most 256 transactions at once, one per clone, beyond N4's 20 agents. Past it, the next clone can't attach. **Affects:** S1, D3.
- **N12. A changed analyzer needs `REBUILD INDEX`.** [3.x to 4.0](https://surrealdb.com/docs/operate/upgrading/3x-to-4x#an-unchanged-define-index-overwrite-keeps-its-index): "an unchanged `OVERWRITE` no longer applies a changed analyzer to a full-text index: after `DEFINE ANALYZER OVERWRITE`, run `REBUILD INDEX`." A future migration of `words` must rebuild `task_title`, `task_body` and `note_text`. **Affects:** S6, `docs/versioning.md`.
- **N13. A failed `UNIQUE` build blocks writes.** [DEFINE INDEX, `CONCURRENTLY`](https://surrealdb.com/docs/reference/query-language/statements/define/indexes#using-concurrently-clause): "while a `UNIQUE` index is in this state, a write that adds a value to it is refused". A migration that redefines `event_task`, `blocks_pair` or `one_parent` and fails leaves writes refused until it is rebuilt or removed; S1's runner reads `building.status` and should report `error` as a failure, not wait for `ready`. **Affects:** S1, D5.
- **N14. A versioned SurrealKV keeps old values.** [SELECT, `VERSION`](https://surrealdb.com/docs/reference/query-language/statements/select#the-version-clause) and [start](https://surrealdb.com/docs/reference/cli/db/commands/start#supported-parameters-for-surrealkv-1) (`?versioned=true&retention=30d`); [REMOVE](https://surrealdb.com/docs/reference/query-language/statements/remove): on a versioned datastore "a `REMOVE TABLE` deletes only the current version of the table's data". It would let a bad write, or M1's `REMOVE TABLE`, be read back from before it, inside the retention, at the cost of disk; an export can't carry versions (`--versions` is refused). Not proposed; recorded for O1 and B1 if N6's hour ever looks too long. **Affects:** O1, B1.
- **N15. The manual doesn't say which clock `time::now()` reads.** [Time functions](https://surrealdb.com/docs/reference/query-language/functions/database-functions/time) say only that it "returns the current datetime". `created_at` and `updated_at` come from SurrealDB's clock, `event.at`, leases and deferrals from `musterd`'s; both run on the PC, so they agree to the clock's precision. **Affects:** none now.
- **N16. `SHOW CHANGES`: what the manual says and doesn't.** [Changefeeds](https://surrealdb.com/docs/learn/querying/real-time/changefeeds) confirms that "`SINCE` includes the entry with this versionstamp itself" and "only accepts a literal value" (S1's `Stmt::show_changes` writes it into the text). It is silent on `LIMIT`'s default of 100 and cap of 1000, for which P0.4 is the evidence. `SINCE <datetime>` works too (tested: `SINCE d'...'` returned the feed), an alternative to `SINCE now_ms << 16` that S6 needn't take. **Affects:** S6, R4.
- **N17. One retention for the whole feed.** [SHOW](https://surrealdb.com/docs/reference/query-language/statements/show): table feeds "are implemented via a single `CHANGEFEED` on the database level", and "where a database and its tables set different durations, the longest one applies to every changefeed in the database". Both are `30d`; a future table feed with a longer duration would lengthen both. **Affects:** R4.
- **N18. The manual says `surreal db start`; the pinned binary takes `surreal start`.** The manual documents the 4.0 "Surreal CLI" (`surreal db start`, `surreal db export`, `surreal db import`); the 4.0.1 server binary still takes `surreal start`, `surreal export` and `surreal import`, as every spike and this review ran them. O1 and B1 should use the spelling of the binary they pin. **Affects:** O1, B1.
- **N19. A new datastore creates `main/main`.** [start](https://surrealdb.com/docs/reference/cli/db/commands/start): `--default-namespace` and `--default-database` default to `main`, "the namespace to create when the datastore is new"; `--no-defaults` creates none. Harmless (P0.3 met it as the session's default database); `--no-defaults` keeps `INFO FOR ROOT` to Muster's own namespace. **Affects:** O1.
- **N20. The token lifetime is a choice.** [Users, expiration](https://surrealdb.com/docs/learn/security/authentication/users#expiration): "Tokens issued by SurrealDB have a default duration of one hour", and a session made with a token "ends when the token expires". S1's `SessionPolicy` assumes 1 h ([`surreal.rs:139-164` on `agent/s1`](https://github.com/aacruzgon/muster/blob/agent/s1/crates/muster-store/src/surreal.rs)); D5's `define-users` should write `DURATION FOR TOKEN` explicitly, so the user and the store can't drift apart. A longer token would cut replacements but not remove the need for them. **Affects:** D5, S1.
- **N21. Size limits.** [RPC protocol, message size limits](https://surrealdb.com/docs/reference/protocols/rpc-protocol#message-size-limits): 128 MiB per WebSocket message on the server, and "the Rust SDK defaults to 64 MiB per message". The schema bounds `title` only; `body`, `report` and a note's `body` are unbounded, so D2 should cap request bodies well below that. Separately, the SDK's `export()` and `import()` are "only supported by HTTP and the local engines" ([docs.rs `Surreal`](https://docs.rs/surrealdb/4.0.1/surrealdb/struct.Surreal.html)), and the workspace's `surrealdb` has `protocol-ws` only (`Cargo.toml:30`), so D5's `restore-test` either runs the `surreal import` CLI against its throwaway server or adds `protocol-http`. **Affects:** D2, D5, W0.
- **N22. Security says the export holds the users; Backup leaves them out (audit, tested).** [`docs/security.md:21`](../security.md): "A viewer's export writes each user with a redacted password hash, so a restored database has no usable users until `define-users` runs". [`docs/backup-and-recovery.md:13`](../backup-and-recovery.md) exports with `--users false`, because a redacted export can't be imported. Backup is right. On 4.0.1, a viewer's export without `--users false` held `PASSSCRAM '[REDACTED]'` lines. Its import as root failed before applying anything, with exit 1 and `Parse error: Invalid SCRAM verifier`, leaving no `task` table. The sentence in Security should say the export leaves the users out. **Affects:** `docs/security.md`, B1.

## Confirmed

Each claim was checked against the manual page named (and, where marked, by the spike or a test here).

**Security**
- `musterd` can't define users, and can't touch other namespaces ([`security.md:22`](../security.md); [DEFINE USER](https://surrealdb.com/docs/reference/query-language/statements/define/user#requirements): "Only the OWNER built-in role grants permissions to create users"; tested: `DEFINE USER`, `DEFINE ACCESS`, `DEFINE DATABASE`, `REMOVE DATABASE` refused).
- `muster_backup` (`VIEWER`) can export ([HTTP `/export`](https://surrealdb.com/docs/reference/protocols/http-protocol#export): "a system user with a role (`VIEWER`, `EDITOR` or `OWNER`) at the database level or above"); a non-owner's export redacts every user's `PASSHASH` and `PASSSCRAM` ([export, passwords](https://surrealdb.com/docs/reference/cli/db/commands/export#passwords-and-credentials-in-an-export)).
- A database user's token lasts 1 h and its session `NONE` by default ([`security.md:27`](../security.md); [Users, expiration](https://surrealdb.com/docs/learn/security/authentication/users#expiration)).
- `--deny-arbitrary-query` with no value refuses every group, system users included ([`security.md:31`](../security.md); [Environment variables](https://surrealdb.com/docs/reference/cli/db/environment-variables): "for all of them when no value is given"); the startup log showed `deny_arbitrary_query=guest, record`.
- Network access and scripting are denied by default, so `--deny-net` and `--deny-scripting` restate the default ([Capabilities](https://surrealdb.com/docs/learn/security/authorization/capabilities); `SURREAL_CAPS_DENY_NET` and `..._SCRIPT` default `true`).
- SurrealDB listens on `127.0.0.1:8000` by default ([`topology.md:9`](../topology.md); [start](https://surrealdb.com/docs/reference/cli/db/commands/start): `--bind` default `127.0.0.1:8000`).

**Transactions**
- Snapshot isolation, taken at the start of the transaction; write-write conflicts fail the later commit; write skew is allowed ([`concurrency.md:3,9,17`](../concurrency.md); [Transactions](https://surrealdb.com/docs/learn/querying/concepts-and-guides/transactions#snapshot-isolation)).
- SurrealKV refuses `SERIALIZABLE` ([`concurrency.md:3`](../concurrency.md); [isolation by storage engine](https://surrealdb.com/docs/learn/querying/concepts-and-guides/transactions#isolation-by-storage-engine): SurrealKV "No"). The in-memory engine does offer it, so a `mem://` test is not a stand-in for the server's isolation ([`testing.md:8`](../testing.md) already keeps concurrency tests on the server).
- Two concurrent `CREATE`s of one id, or of one `UNIQUE` value, conflict at commit ([`concurrency.md:67`](../concurrency.md), the `request` record; [unique indexes under concurrent writes](https://surrealdb.com/docs/learn/querying/concepts-and-guides/transactions#unique-indexes-under-concurrent-writes)).
- A conflict is a kind: `Query` with detail `TransactionConflict`, wire code `-32009`; `TokenExpired` and `SessionExpired` are `NotAllowed(Auth(...))` ([`concurrency.md:56,58`](../concurrency.md); [Errors](https://surrealdb.com/docs/reference/protocols/errors#error-details); [Rust, error handling](https://surrealdb.com/docs/reference/rust/concepts/error-handling): "match on the error's kind rather than on its message").
- A statement error doesn't fail the call; it must be read with `.check()` or `.take_errors()` before committing ([`concurrency.md:57`](../concurrency.md); [Rust, transactions](https://surrealdb.com/docs/reference/rust/concepts/transactions); [Rust, error handling](https://surrealdb.com/docs/reference/rust/concepts/error-handling)).
- `Surreal::clone()` is a new session that replays the attach, sign-in and `USE` over a remote connection ([`concurrency.md:58`](../concurrency.md); [Rust, multiple sessions](https://surrealdb.com/docs/reference/rust/concepts/multiple-sessions): "every clone costs a series of network round trips").
- `BEGIN READ ONLY` refuses every write ([`concurrency.md:69`](../concurrency.md); [BEGIN, read-only](https://surrealdb.com/docs/reference/query-language/statements/begin#read-only-transactions)).
- `begin`, `commit` and `cancel` exist over WebSocket only ([RPC protocol](https://surrealdb.com/docs/reference/protocols/rpc-protocol#begin)).
- `$token`, `$auth`, `$session` and `$access` can't be bound; 4.0 also protects `$this`, `$value`, `$before`, `$after` and the rest inside blocks ([`concurrency.md:59`](../concurrency.md); [3.x to 4.0](https://surrealdb.com/docs/operate/upgrading/3x-to-4x#parameters-that-surrealdb-binds-itself-are-protected)). S1's `Param` refuses both sets; the manual says a query variable of the second kind still binds but is shadowed in clauses, so refusing it is the safe reading.
- Reading an undefined table is an error ([`concurrency.md:60`](../concurrency.md); [3.x to 4.0, a record id on an undefined table](https://surrealdb.com/docs/operate/upgrading/3x-to-4x#a-record-id-on-an-undefined-table)).
- The 4.0 SDK refuses a 3.x server and the reverse, so the SDK's major version follows the server's ([`versioning.md:8`](../versioning.md); [3.x to 4.0, SDK version checks](https://surrealdb.com/docs/operate/upgrading/3x-to-4x#sdk-version-checks)).

**Schema**
- `SCHEMAFULL` objects refuse undeclared keys, and `FLEXIBLE` relaxes one field ([`data-model.md:35`](../data-model.md); [DEFINE FIELD, flexible](https://surrealdb.com/docs/reference/query-language/statements/define/field#flexible-data-types)).
- `VALUE` runs on every write and `READONLY` refuses a change; `created_at VALUE time::now() READONLY` keeps its first value through later updates (tested: an `UPDATE` of `title` and `rev` kept `created_at` and moved `updated_at`; `SET created_at` was refused with `field is readonly`) ([DEFINE FIELD, `VALUE`](https://surrealdb.com/docs/reference/query-language/statements/define/field#using-the-value-clause-to-set-a-fields-value)).
- Sized numbers: a `u8` or `u32` field converts a fitting integer and refuses the rest; `5u8 == 5`, and a `UNIQUE` index treats them as one value (so `event_task` works with `int` bindings); a record id keeps the number's type, so `['uwb', 1u32]` is another record ([`data-model.md:30`](../data-model.md); [Numbers, sized numbers](https://surrealdb.com/docs/reference/query-language/language-primitives/data-types/numbers#sized-numbers)).
- A `UNIQUE` index doesn't compare `NONE`, even with 4.0's `NULLS NOT DISTINCT`, which only makes `NULL` take part; so `subscription`'s `[address, project]` id is the right fix ([`data-model.md:19`](../data-model.md); [unique index](https://surrealdb.com/docs/reference/query-language/statements/define/indexes#treating-null-as-a-value-with-nulls-not-distinct)).
- A `FULLTEXT` index takes one field ([`data-model.md:154`](../data-model.md); [full-text index](https://surrealdb.com/docs/reference/query-language/statements/define/indexes#full-text-search-fulltext-index)); `snowball(english)` lowercases and stems ([DEFINE ANALYZER, snowball](https://surrealdb.com/docs/reference/query-language/statements/define/analyzer#snowballlanguage)), so the `lowercase` filter is redundant and harmless.
- `ENFORCED` refuses an edge to a missing record ([`data-model.md:172`](../data-model.md); [DEFINE TABLE, `ENFORCED`](https://surrealdb.com/docs/reference/query-language/statements/define/table#using-enforced-to-ensure-that-related-records-exist)).
- Compatibility level 4 refuses a field change that existing records might not fit unless it says `MIGRATE EXISTING ROWS`; a named migration runs once and a reused name with another transform is refused; `FALLBACK` is needed unless the server can prove the transform can't fail; a field an index reads can't be migrated until the index is removed; `INFO FOR TABLE` lists `migrations` and `guaranteed` ([`versioning.md:26-34`](../versioning.md); [DEFINE FIELD, migrating existing records](https://surrealdb.com/docs/reference/query-language/statements/define/field#migrating-existing-records), [DEFINE DATABASE, compatibility level](https://surrealdb.com/docs/reference/query-language/statements/define/database#compatibility-level)). The manual adds that reads already see converted values, so waiting for `guaranteed` is for the runner's record, not for correctness.
- A `DEFINE INDEX` in the transaction that wrote the table is refused ([`versioning.md:29`](../versioning.md); [defining an index inside a transaction](https://surrealdb.com/docs/reference/query-language/statements/define/indexes#defining-an-index-inside-a-transaction)).
- `IF NOT EXISTS` leaves an existing definition alone and `OVERWRITE` replaces it ([`versioning.md:26`](../versioning.md); each DEFINE page).
- An array id's project is one key range, `['uwb', NONE]..=['uwb', ..]`, numbers sort before strings, and a range with an open end continues past the project, which the closed form avoids ([`data-model.md:27`](../data-model.md); [Record IDs, record ranges](https://surrealdb.com/docs/reference/query-language/language-primitives/data-types/record-ids#record-ranges)).

**Change feeds**
- `CHANGEFEED <duration>` on a table, read with `SHOW CHANGES FOR TABLE ... SINCE ... LIMIT`; a create appears as `update`; a table's first entry is its `define_table`; `INCLUDE ORIGINAL` adds before-images that Muster doesn't need, since it reads `event` rows ([ADR 0004](../decisions/0004-notifications-from-the-change-feed.md); [SHOW](https://surrealdb.com/docs/reference/query-language/statements/show); [Changefeeds](https://surrealdb.com/docs/learn/querying/real-time/changefeeds)).
- `SHOW CHANGES` needs `VIEWER` or more, so `musterd` (`EDITOR`) can read it ([SHOW, requirements](https://surrealdb.com/docs/reference/query-language/statements/show#requirements)).
- A change older than the retention is gone, and a reader that stops longer than it must resynchronise from an export ([ADR 0004](../decisions/0004-notifications-from-the-change-feed.md) consequences; [Changefeeds](https://surrealdb.com/docs/learn/querying/real-time/changefeeds#copying-changes-to-another-instance)).

**Backup**
- `surreal export` and `surreal import` work over HTTP only; the SDK's `export()` and `import()` don't work over WebSocket ([`backup-and-recovery.md:13`](../backup-and-recovery.md); [Rust `export()`](https://surrealdb.com/docs/reference/rust/methods/export): "WebSocket connections currently do not support exports and imports").
- An export holds no change feed, no record history and no access keys; users are left out with `--users false` ([Backups, what a dump does not restore](https://surrealdb.com/docs/operate/self-hosted/backups-and-recovery#what-a-dump-does-not-restore)).
- `OPTION IMPORT` disables "events, live queries, field processing, and result output", and `/import` requires it ([`backup-and-recovery.md:30`](../backup-and-recovery.md); [export, `OPTION IMPORT`](https://surrealdb.com/docs/reference/cli/db/commands/export#option-import-keyword)); a restore through `/sql` would run `VALUE` clauses.
- From 4.0 an export that fails part-way makes the command fail, where 3.x could leave a truncated file ([export](https://surrealdb.com/docs/reference/cli/db/commands/export#example-usage)).

**Storage**
- SurrealKV is the only on-disk engine in 4.0's binary, TiKV is a separate `surreal-tikv` build, and a 3.x datastore is refused in place unless opted in, so [`versioning.md:21`](../versioning.md)'s export-and-import path is the supported one ([`risks.md:3`](../risks.md); [3.x to 4.0](https://surrealdb.com/docs/operate/upgrading/3x-to-4x#rocksdb-and-indexeddb-are-removed)).
- `sync=every` is the default and syncs each transaction before it is confirmed, so a committed write survives a crash ([`topology.md:27`](../topology.md), N5; [start](https://surrealdb.com/docs/reference/cli/db/commands/start#supported-parameters-for-surrealkv-1)).
- A SurrealKV directory must be copied only while no process has it open ([Backups](https://surrealdb.com/docs/operate/self-hosted/backups-and-recovery#backing-up-an-embedded-database)), which is why the design copies exports, not the directory.
- `SIGTERM` starts a graceful stop and "a second signal during the shutdown stops the process at once" ([start, stopping the server](https://surrealdb.com/docs/reference/cli/db/commands/start#stopping-the-server)); P0.4 saw a second `SIGTERM` fail to end a hung stop, so [`operations.md:15`](../operations.md)'s `SIGKILL` after a timeout stays.

## Pages read

All at `https://surrealdb.com/docs/`, from `surrealdb/docs.surrealdb.com` at `173c37cb`:

- `operate/upgrading/3x-to-4x`, `operate/self-hosted/backups-and-recovery`, `operate/self-hosted/deployment-models`
- `reference/query-language/statements/define/user`, `.../define/table`, `.../define/field`, `.../define/database`, `.../define/indexes`, `.../define/analyzer`, `.../define/event`, `.../alter/field`, `.../remove`, `.../show`, `.../begin`, `.../select` (the `VERSION` and `FOR UPDATE` clauses)
- `learn/security/authentication/users`, `learn/security/authorization/capabilities`
- `learn/querying/concepts-and-guides/transactions`, `learn/querying/real-time/changefeeds`
- `learn/data-models/full-text-search/scoring-and-ranking`, `learn/data-models/full-text-search/search-indexes`
- `reference/query-language/language-primitives/data-types/numbers`, `.../data-types/record-ids`, `.../language-primitives/operators` (matches)
- `reference/query-language/functions/database-functions/search`, `.../time`
- `reference/cli/db/commands/start`, `reference/cli/db/commands/export`, `reference/cli/db/commands/import`, `reference/cli/db/environment-variables`
- `reference/protocols/errors`, `reference/protocols/rpc-protocol`, `reference/protocols/http-protocol` (`/export`, `/import`)
- `reference/rust/concepts/transactions`, `.../concepts/error-handling`, `.../concepts/multiple-sessions`, `.../concepts/concurrency`; `reference/rust/methods/begin`, `.../signin`, `.../authenticate`, `.../connect`, `.../new`, `.../export`, `.../import`
- docs.rs, `surrealdb` 4.0.1: [`Config`](https://docs.rs/surrealdb/4.0.1/surrealdb/opt/struct.Config.html), [`Transaction`](https://docs.rs/surrealdb/4.0.1/surrealdb/method/struct.Transaction.html), [`Error`](https://docs.rs/surrealdb/4.0.1/surrealdb/struct.Error.html), [`Surreal`](https://docs.rs/surrealdb/4.0.1/surrealdb/struct.Surreal.html)
