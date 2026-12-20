# 0005. What the SurrealDB documentation review changed

- **Status:** accepted; Q6's figure for N9 superseded on 2026-11-25: it is 2 GB now, and `musterd` has a `MemoryMax=` of its own ([Operations](../operations.md#services-on-the-pc)); Q6's `768M` superseded on 2026-12-10 by `1152M` ([issue #106](https://github.com/aacruzgon/muster/issues/106)), and that on 2026-12-13 by `1536M` ([issue #151](https://github.com/aacruzgon/muster/issues/151))
- **Date:** 2026-11-24

## Context

The [SurrealDB documentation review](../reviews/surrealdb-docs.md) read the official manual against every SurrealDB claim in the design and tested 4.0.1 wherever the two disagreed, and its audit reran the tests. It found two must-fix gaps, the editor role's reach (M1) and a new data directory with no root user (M2), and seven design questions (Q1 to Q7). The review stays as it was written; this record says what was decided, and the design docs carry the decisions.

## Decision

Chosen by the user:

- **M1: state it and guard it.** `musterd` keeps the `EDITOR` role, the narrowest that can write. [Security](../security.md#surrealdb-credentials) says what it can do: define, alter and remove tables, fields, indexes, events, analyzers, functions and params, `REMOVE TABLE` with its records included, but not users, access or other databases. A store test refuses `DEFINE`, `ALTER` and `REMOVE` in `muster-store`'s query text; `musterd` at startup, and `muster doctor`, compare `INFO FOR DB` with the schema the binary expects, and on drift `musterd` exits with status 78 and stays down (`RestartPreventExitStatus=78` on its unit), a restart being no cure, while `muster doctor` names the drift from the journal. The hourly export stays the recovery. A record-access identity for `musterd` (the review's second option) was not taken: its queries would hit `--deny-arbitrary-query guest,record`, every query would evaluate permissions, and `SHOW CHANGES` refuses record users.
- **Q4: every word, anywhere.** A multi-word `muster search` matches a task only when every word appears in its title, body or one of its notes, in any combination. A single `@@` needs every word in one field, so a task whose words are split between its title and body, or a note, would be no hit. The store intersects the per-word hits and ranks them by summed BM25 score ([Data model](../data-model.md#search)).
- **Q5: stop, migrate, start.** `cargo xtask deploy` stops `musterd`, runs the migration, starts the new `musterd` and waits for `/readyz`. Agents see a short outage, exit 6, which their leases outlast ([Operations](../operations.md#install-and-update)).

Decided by the orchestrator:

- **M2.** `muster-surreal` gives the initial root credentials, `SURREAL_USER` and `SURREAL_PASS` from `/etc/muster/root.pass`, through the environment on every start (`LoadCredential=` and a wrapper), never `--password`. They are ignored once a root exists; setup and restores rely on them.
- **Q1.** The dependants' `rev` bumps stay, as P0.5 proved them. `SELECT ... FOR UPDATE` on both sides is recorded as a later option, to be proven by T2's controls first ([Concurrency](../concurrency.md#leases)).
- **Q2.** The database is `STRICT`, defined at setup as root by `define-users`. It costs one keyword and refuses a write, index or edge on an undefined table, the mistake that left P0.2 and P0.6 with silent schemaless tables. The export's `DEFINE DATABASE OVERWRITE ... STRICT` line needs root, which the restore already uses.
- **Q3.** Synchronous events refuse a task's delete, an event's update, and an event's delete within the 365-day retention, the one delete B3's archive job makes ([Data model](../data-model.md#database-guards)). They hold against a bug, not against the editor role, which can remove them; the schema check catches that.
- **Q6.** `muster-surreal` runs under `MemoryMax=768M`, with the block cache (128 MiB) and memtable (64 MiB) set explicitly on the data path. Left alone, SurrealKV sizes its cache to about half the machine's memory and its memtable to 1 GiB, so nothing held N9's 1 GB; the limit leaves `musterd` the rest of it, and the explicit sizes keep the cache off the 16 MiB floor the limit alone would give it. Phase 4's load test measures it against N9.
- **Q7.** The store bounds every call at 2 seconds with one `tokio::time::timeout` over all its attempts, conflict retries included, and cancels the transaction in flight on expiry, answering exit 6. A bound per transaction would let a call that retries outlast the CLI's 3 seconds. Over `ws://`, neither the SDK's `Config` timeouts nor the server's `--transaction-timeout` bound a client-side transaction, and no server-wide `--query-timeout` is set, since it would stop index builds.
- **N22.** A viewer's export leaves the users out (`--users false`), since one that holds them fails to import as root; Security now says so.

The review's notes go to the tasks they affect: N2 (a non-zero import is a failed restore), N8 (`--deny-http=`), N12 (`REBUILD INDEX` after an analyzer change), N13 (a failed `UNIQUE` build fails the migration), N19 (`--no-defaults`), N20 (`DURATION FOR TOKEN` written out), N21 (request bodies capped at 4 MiB; `restore-test` through the `surreal import` CLI), and the rest in their roadmap rows.

## Consequences

- A new store task, S1b, brings `muster-store` up to these decisions before S2 to S6 build on it ([Roadmap](../roadmap.md#phase-1-server-and-cli-core)).
- The search ranking replaces the field-first order that `Store::search` and `SearchField` document, which is a contract change of its own, merged before S6.
- A deploy is a short outage instead of a migration under live writes.
- The schema the binary expects is generated from the migrations and ships with it, so every migration regenerates it.
- The memory bound and the 2-second store-call bound are estimates until Phase 4's load test measures them at N4's scale.
