# Development roadmap

Muster is built by parallel `rex-agent` workers, each on its own branch and worktree, with every merge audited ([audit procedure](development/audit.md)). The order puts correctness before convenience: the docs are audited before any code is written, claims are proven atomic before any agent depends on them, and backups are proven restorable before real work lives in Muster.

Nothing in a phase starts before the previous gate passes. Within a phase, tasks in different **lanes** run at the same time; within a lane, a task starts when the tasks it depends on have merged, so two tasks of one lane with no dependency between them (S2 and S3) run together.

```mermaid
flowchart LR
  A["Gate A<br/>docs audited"] --> P0["Phase 0<br/>spikes"]
  P0 --> G0{"Gate 0"}
  G0 --> P1["Phase 1<br/>store · server · CLI · tests<br/>4 lanes"]
  P1 --> G1{"Gate 1"}
  G1 --> P2["Phase 2<br/>leases, safety, backups<br/>3 lanes"]
  P2 --> G2{"Gate 2"}
  G2 --> P3["Phase 3<br/>rex-agent integration"]
  P3 --> G3{"Gate 3"}
  G3 --> P4["Phase 4<br/>scale and convenience"]
```

## How parallel work is organised

- **One task, one worker, one branch.** `rex-agent spawn --worktree --role <role>` with the task's brief. Branches are `agent/<task-id>`, for example `agent/s4`. Each task ends in a pull request; nothing is pushed to `main` ([pull requests and CI](development/pull-requests.md)).
- **Lanes own files.** A lane's tasks touch only that lane's files (the "Owns" column), so parallel branches don't conflict. A task that must touch another lane's file says so in its brief, and the orchestrator sequences it.
- **Contracts first.** The types in `muster-core`, the `Store` trait in `muster-store` and every request, response and view type in `muster-api`, with the table of operations (`muster_api::OPERATIONS`), are declared and audited before Phase 1 ([Gate A](#gate-a-the-docs-are-audited)). Lanes build against them: D2's routes and C2's client both follow `OPERATIONS` and the `muster-api` types, and neither adds API types of its own. The server and CLI lanes don't wait for the database: they use **T0**, an in-memory `Store`, until S6 lands.
- **Shared files.** The root `Cargo.toml` and `Cargo.lock`, each crate's `Cargo.toml` and `muster-testkit/src/lib.rs` belong to W0, which adds every Phase 1 dependency before the lanes start. A later task that needs another dependency says so in its brief, and a lockfile conflict is resolved by merging `main` and regenerating the lock.
- **One owner per crate root.** A crate root that several tasks add modules to belongs to one task, which declares those modules up front as empty files or stubs, so the others fill their own files and never edit the root: `muster-testkit/src/lib.rs` is W0's, `crates/muster/src/main.rs` C1's and `crates/musterd/src/{lib,main}.rs` D1's. `crates/muster-store/src/surreal.rs` is split the same way (S1's `impl Store` calling per-module functions). The one exception is D3, which edits the startup wiring in `musterd`'s `lib.rs` and `main.rs` to start `musterd` on the real store: only that wiring, after D1 has merged, and while no other task edits those files.
- **A contract change is its own task.** Changing a shared type or the `Store` trait mid-phase is a small task of its own, merged first; the lanes then catch up with `main`.
- **Roles** ([below](#roles)): `deep` (Opus, high) for the store's transactions, concurrency, audits and design-heavy tasks; `build` (Sonnet, high) for well-specified server, CLI and test work; `quick` (Haiku, xhigh) for mechanical work (fixtures, goldens, renames).
- **Every merge is audited.** The audit is a separate `deep` worker that didn't write the code. It posts its report on the pull request and sets the required `audit` status on the head it audited. Must-fix findings are fixed on the branch and re-audited before the orchestrator merges, one pull request at a time.
- **At most 4 implementation workers at once**, plus their auditors, so reviews keep up and the machines aren't saturated by parallel `cargo` builds. Auditors start as workers finish, and at most 6 `cargo` builds run at once, workers and auditors together.

## Gate A: the docs are audited

Before any code beyond the declared contracts. Four read-only `deep` auditors run in parallel, each reporting by the [doc-audit procedure](development/audit.md#doc-audits):

| Id | Scope | Checks |
| --- | --- | --- |
| A1 | Every doc and ADR | Consistency: statuses, transitions, exit codes, paths, ports, users, counts, names; docs against the ADRs |
| A2 | [Data model](data-model.md), [lifecycle](lifecycle.md), [concurrency](concurrency.md), ADRs 0003 and 0004, `muster-core`'s lifecycle, readiness and lease code | Correctness: can two agents hold one task; races between claims, leases, links and the reaper; the code matches the docs' rules |
| A3 | [Topology](topology.md), [security](security.md), [operations](operations.md), [backup](backup-and-recovery.md), [versioning](versioning.md), ADR 0002 | External claims against primary sources: SurrealDB 4.0.1, systemd on Debian 13, Tailscale, launchd, age, OpenAPI 3.2 and utoipa 6 |
| A4 | `crates/`, [Rust house style](development/rust-style.md), this roadmap | The declarations against the docs and the house style; whether the lanes below are really independent and complete |

**Gate A passes** when every must-fix finding is applied to the docs or the declarations and a short re-audit confirms it.

## Phase 0: spikes

**Done (2026-11-24).** Nine independent checks ([open question 7](risks.md)), one small worker each, all at once. Each wrote its finding to `docs/spikes/<id>.md` with the commands run and their output, touched no live system, and was audited before it merged (the audit comments on pull requests #10 to #18). Where an audit and its spike disagreed, the audit's finding was applied.

| Id | Check | Verdict | Finding |
| --- | --- | --- | --- |
| P0.1 | Array record ids `task:['uwb', 17]` and range scans | partly: ids and ranges hold, but a range has no order | [p0-1](spikes/p0-1.md) |
| P0.2 | Two `FULLTEXT` indexes, on `title` and on `body`, searched with `title @1@ $q OR body @2@ $q`, and one on notes | partly: search holds; the sketch's `note` was created schemaless | [p0-2](spikes/p0-2.md) |
| P0.3 | `surreal export --users false` as a database viewer, and a restore that defines the users again as root; also whether an export that includes the users imports at all | confirmed, with gaps: the `http://` endpoint, the import's role, all three users | [p0-3](spikes/p0-3.md) |
| P0.4 | `CHANGEFEED`, `SHOW CHANGES ... SINCE ... LIMIT` from a saved versionstamp + 1, across a restart and under concurrent writers | partly: the cursor holds, but a lower versionstamp can become visible after a higher one | [p0-4](spikes/p0-4.md) |
| P0.5 | One-record commit conflicts under 20 concurrent writers, through the Rust SDK's client-side transactions | confirmed: one winner in 400 of 400; three SDK rules for `muster-store` | [p0-5](spikes/p0-5.md) |
| P0.6 | Load the whole schema sketch, run `BEGIN READ ONLY`, and a named `ALTER FIELD ... MIGRATE` twice and on an indexed field | partly: the sketch loads, but not twice, and `event` refused every field | [p0-6](spikes/p0-6.md) |
| P0.7 | `LoadCredential=` in a systemd user unit | partly: it works; `ProtectHome=yes` breaks it | [p0-7](spikes/p0-7.md) |
| P0.8 | Tailscale WhoIs from a non-root process | confirmed; nodes are named by `ComputedName` and the owner's user ID | [p0-8](spikes/p0-8.md) |
| P0.9 | Binding the tailnet address with `IP_FREEBIND` before Tailscale is up | confirmed; the Mac's fallback retries only on `EADDRNOTAVAIL` | [p0-9](spikes/p0-9.md) |

**Gate 0 passes** when each spike's finding is recorded and any design change it forces is applied to the docs (and re-audited if it touches a contract).

**Gate 0's status.** Every finding is recorded, and the design changes, with the user's four decisions (the change feed's overlap and clock guard, lingering, Tailscale key expiry, `StateDirectory=musterd`), are applied in one pull request, "docs: apply the Phase 0 findings (Gate 0)". It also completed the schema sketch and loaded it into 4.0.1 ([check](spikes/gate-0-schema.md)). It changes three contracts, so it is re-audited before Phase 1 starts: `muster_core::Versionstamp` and `check_clock`, with `Store::changes_since` returning `ChangeSet`s; `muster_core::SearchText` and `SearchField`, with `Store::search` returning `SearchHit`s; and `GET /v1/search` answering `SearchResults`. Its audit added a fourth: `HistoryEntry`'s task is an `EventTask` with a `HistoryPosition` (the task's `rev` after the commit, and the event's place in it), which orders `Store::events`. Gate 0 passes when that audit has no must-fix finding left.

**Tests the spikes hand to Phase 1.** Each spike's program is the shape of a test to port, not code to keep:

- **P0.4's load test** (`spikes/p0-4/p04.py load`: writers that log every attempt, a follower, a watchdog for late stamps, and the audit of lost and repeated changes) goes to S6 (`changes_since`) and R4 (the notifier), against the real store with the overlap, expecting 0 skips. R4's port also restarts SurrealDB with the clock behind the newest stamp, expecting `musterd` to refuse writes until the clock passes it, and measures stamp-to-visible time on the PC's own disk, where SurrealKV syncs every commit (the spike ran on tmpfs). R4 also runs the notifier under the real hardened unit, to confirm its `ReadWritePaths=` list: `rex-agent tell` to a Claude session on the PC and to the Mac, writing `~/.claude/rex-agent`.
- **P0.5's race and write-skew tests** go to T2's concurrency suite (`crates/muster-store/tests/concurrency.rs`): the 20-way claim race with the barrier before `begin` and with the barrier after every racer's read, the racing links with `counter:graph`, and the claim against `link a blocks b` and against `reopen a`, each beside a control without its bump, so a test that can't see the skew fails loudly ([Testing](testing.md#the-concurrency-tests-in-detail)).

## Phase 1: server and CLI core

Four lanes, after one workspace task, and contract changes (K), each merged before the tasks that build on it. Their tasks and what each depends on:

| Id | Lane | Task | Depends on | Owns | Role |
| --- | --- | --- | --- | --- | --- |
| W0 | workspace | Every Phase 1 dependency in the workspace and crate manifests, `socket2` with its `all` feature for D1's bind included; `muster-testkit` depends on `muster-store`. `muster-testkit/src/lib.rs` declares T0's, T1's and T2's modules up front (`mem`, `surreal`, `proxy`, `history`), each an empty file, so those tasks never edit it | Gate 0 | root `Cargo.toml`, `Cargo.lock`, `crates/*/Cargo.toml`, `crates/muster-testkit/src/lib.rs` | quick |
| T0 | tests | In-memory `Store` (`MemStore`) that follows the core's rules, idempotent replay included, for the server and CLI lanes | W0 | `crates/muster-testkit/src/mem.rs` | build |
| S1 | store | Schema `0001_init.surql` from the [data model's sketch](data-model.md), the migration runner (`musterd admin migrate`, store side, with [versioning's rules](versioning.md#schema-migrations)), the `request` table, the connection (token sessions, the clock guard's read on each new connection: [Concurrency](concurrency.md#how-muster-store-talks-to-surrealdb)), and a full `impl Store` in `surreal.rs` whose methods call per-module functions that start as stubs | W0 | `schema/`, `crates/muster-store/src/{lib,surreal,schema,migrate,request}.rs` | deep |
| S1b | store | The store brought up to the [SurrealDB review's](reviews/surrealdb-docs.md) decisions ([ADR 0005](decisions/0005-surrealdb-review-decisions.md)): the no-DDL test, which fails on `DEFINE`, `ALTER` or `REMOVE` in any query text in `muster-store` ([Testing](testing.md#the-store-tests-in-detail)); the startup schema check's store side, the definitions each schema version expects (a golden in `schema/` with one generator, which applies the migrations to a scratch server: [rule 19](development/rust-style.md#tests)) and a comparison of `INFO FOR DB` and each `INFO FOR TABLE` with it, over every definition but users and access methods, that names each one missing, extra or changed ([Operations](operations.md#services-on-the-pc)); the guards `no_task_delete` and `append_only` in `0001_init.surql` and in the data model's sketch together, which S1's test keeps alike ([Data model](data-model.md#database-guards)), and `STRICT` on the test servers' database, as setup defines production's, with `ScratchServer` also taking Security's new `--deny-http=` and `--no-defaults` flags; the 2-second timeout around every store call, its conflict retries included, cancelling the transaction in flight on expiry ([Concurrency](concurrency.md#retries-and-timeouts)); the runner reporting a `UNIQUE` build that ends in `error` as a failure ([Versioning](versioning.md#schema-migrations)); `muster-testkit`'s proxy tests that drive the SDK moved into `muster-store/tests/`, dropping the testkit's `surrealdb` dev-dependency ([rule 1](development/rust-style.md#structure)); S1's `#[ignore]`d server tests moved onto T1's `ScratchServer`, so they run wherever CI sets `MUSTER_REQUIRE_SURREAL=1`, with one binary variable, `MUSTER_SURREAL_BIN`; and the query added to `RequestHash`'s and `WriteContext`'s doc comments, as [Concurrency](concurrency.md#retries-and-timeouts) states the hash | S1, T1 | S1's files; `crates/muster-store/tests/`; `crates/muster-testkit/tests/proxy_surreal.rs`; `crates/muster-testkit/Cargo.toml` (W0's, sequenced by the orchestrator); `ScratchServer`'s flags and database definition in `crates/muster-testkit/src/surreal.rs` | deep |
| S2 | store | Reads: `ready`, `task`, `tasks`, `links`, `notes`, `events`, `status` | S1b | `crates/muster-store/src/read.rs` | build |
| S3 | store | Creates, edits, links: numbering, cycle check, `counter:graph`, both ends' `rev` | S1b | `crates/muster-store/src/write.rs` | deep |
| S4 | store | Claims: claim, renew, release, expiry; `claim_epoch`, `last_claim` and how it ended | S3 | `crates/muster-store/src/claim.rs` | deep |
| S5 | store | Close, block (with `--force`), unblock, reopen, defer, notes; dependant `rev` bumps | S4 | `crates/muster-store/src/lifecycle.rs` | deep |
| K4 | contract | Q4's ranking in the contract ([ADR 0005](decisions/0005-surrealdb-review-decisions.md)): `Store::search`'s and `SearchField`'s doc comments, the `muster-api` text that describes the order, and T0's `MemStore` rank hits that have every word somewhere in the task (title, body or a note) by their summed BM25 score, then by task id, replacing the field-first order ([Data model](data-model.md#search)); `MemStore` matches each word on its own and sums its own per-word scores in their place | T0 | `Store::search`'s doc comment in `crates/muster-store/src/lib.rs`; `SearchField`'s in `crates/muster-core/src/search.rs`; the search docs in `crates/muster-api/src/{response,schema}.rs`; `crates/muster-testkit/src/mem.rs` | build |
| S6 | store | `search`: every word anywhere in the task, its hits intersected per word and ranked by summed BM25 score ([Data model](data-model.md#search)), as K4 declares it; `changes_since` by versionstamp, with P0.4's load test, `deferrals_ended`, projects, subscriptions, agents. Its repo mapping uses K6's rule, `muster_core::RepoRemote`, and doesn't write a third copy | S2, K4 | `crates/muster-store/src/{feed,meta}.rs` | build |
| D1 | server | `musterd` skeleton, as a library with a thin binary: config, auth (token file, Tailscale peer by `ComputedName` and owner: [Security](security.md#who-can-reach-what)), headers, problem mapping, the bind (`IP_FREEBIND` through `socket2`, the address check, the Mac's retry: [Topology](topology.md#addresses-and-ports)), `/healthz`, `/readyz`. Declares the `routes`, `reaper`, `cleanup` and `admin` modules (and the `admin` subcommand's dispatch), and Phase 2's `doctor` and `metrics`, as stubs, so D2, D5 and O2 never edit `lib.rs` or `main.rs`, and D3 edits only their startup wiring ([one owner per crate root](#how-parallel-work-is-organised)) | W0 | `crates/musterd/src/{lib,main,config,auth,error}.rs` | build |
| D2 | server | `/v1` routes over the `Store` trait, following `muster_api::OPERATIONS`, idempotency keys and replay, request bodies capped at 4 MiB ([CLI and API](cli-and-api.md#the-http-api)), against T0 | D1, T0 | `crates/musterd/src/routes/` | build |
| D3 | server | The reaper (its decision is `muster_core::decide_expiry`), `request` row cleanup after 24 hours, agent retirement after 30 days, the clock guard (writes refused while the clock is behind the change feed: [ADR 0004](decisions/0004-notifications-from-the-change-feed.md)), and `musterd` on the real store: D1's startup wiring in `lib.rs` and `main.rs`, and nothing else in those files, with no other task editing them meanwhile. The wiring runs S1b's schema check before serving and on drift exits with status 78, which the unit doesn't restart ([Operations](operations.md#services-on-the-pc)), and maps a store call's timeout (`StoreError::Unavailable`) to exit 6 | D2, S4, S5, S6 | `crates/musterd/src/{reaper,cleanup}.rs`; the startup wiring in `crates/musterd/src/{lib,main}.rs` | build |
| D4 | server | `cargo xtask openapi`, the committed `openapi.yaml`, and CI's drift, `openapi: 3.2.0` and oasdiff checks | D2 | `xtask/`, `openapi.yaml`, CI | build |
| D5 | server | `musterd admin`: the admin socket, `migrate` (the `musterd` side: the subcommand, its connection as `muster_admin` and its output, a failed index build reported as a failure, and a refusal while `musterd` is running, found by its admin socket answering; the runner is S1's), `expire-all` (its decision, `muster_core::decide_expire_all`, and `Store::expire_all` exist, declared by the contract task K1: it ends live leases too, which `decide_expiry` never does), `verify`, `restore-test` (a throwaway `surreal start memory`, the `surreal import` CLI as its root, since the SDK's import needs HTTP, and any non-zero exit a failure: [Backup](backup-and-recovery.md#how-an-export-is-made)), `define-users` (as root: the namespace and `DEFINE DATABASE main STRICT` if they don't exist, then the users, with `DURATION FOR TOKEN 1h, FOR SESSION NONE` written out to match the store's session policy: [Security](security.md#surrealdb-credentials)), machine-token storage and `token rotate` | D1, S1 | `crates/musterd/src/admin/` | build |
| C1 | CLI | Config, agent name, HTTP client, retries with idempotency keys, exit codes; `main.rs`'s dispatch to `commands`, whose `mod.rs` declares one stub module per command, Phase 2's `export` and `doctor` included | W0 | `crates/muster/src/{main,config,client}.rs`, `crates/muster/src/commands/mod.rs` | build |
| C2 | CLI | The Phase 1 commands (ready, show, list, search, create, edit, link, unlink, claim, renew, release, close, block, unblock, reopen, defer, note, project, status), against `musterd` over T0, each in the module C1 created for it; it doesn't edit `main.rs` or `commands/mod.rs` | C1, D2 | `crates/muster/src/commands/` (not `mod.rs`) | build |
| C3 | CLI | `--json` goldens and `muster schema` | C2 | `crates/muster/tests/`, `tests/golden/` | quick |
| T1 | tests | `muster-testkit`: throwaway SurrealDB, the fault proxy | W0 | `crates/muster-testkit/src/{surreal,proxy}.rs` | build |
| T2 | tests | The concurrency suite ([Testing](testing.md#the-concurrency-tests-in-detail)) and its linearizability checker | T1, S5, C2, D3 | `crates/muster-store/tests/concurrency.rs`, `crates/muster-testkit/src/history.rs` | deep |
| T3 | tests | API contract tests against `openapi.yaml` | D3, D4 | `crates/musterd/tests/contract.rs` | build |

Up to four workers run at once: after W0, S1, D1, C1 and T0 (or T1). The store lane is the critical path (S1, S1b, then S3 to S5), so its tasks get `deep` workers and are audited as soon as each one finishes. `doctor` is O2's, `export` B1's, `watch` and the stream R4's, and `import` and `graph` Phase 4's.

**Gate 1 passes** when the claim-race and racing-link tests pass against the real server (T2), and N2 and N3 latency are met from the Mac, against `musterd` and SurrealDB started by hand on the PC on a test namespace and port (the systemd units come in O1).

## Phase 2: leases, safety and backups

Three lanes:

| Id | Lane | Task | Depends on | Owns | Role |
| --- | --- | --- | --- | --- | --- |
| B1 | backup | Hourly export as `muster_backup` (`--users false`), `restore-test`, encryption, manifests, retention; `muster export`, `GET /v1/export` and the store's export (a contract change), for the daily JSONL copy. The export of the `STRICT` database starts with `DEFINE DATABASE OVERWRITE ... STRICT`, which needs root: `restore-test` imports as its throwaway server's root, and so does a restore. `restore-test` is also what keeps an export a single snapshot, which the manual doesn't promise ([review N1](reviews/surrealdb-docs.md#notes)) | Gate 1 | `deploy/backup/`, `deploy/systemd/muster-backup.*`, `crates/muster-store/src/export.rs`, `crates/musterd/src/routes/export.rs`, `crates/muster/src/commands/export.rs` | build |
| B2 | backup | The P7 copy job (launchd) with its receipts, the weekly decrypt drill, the restore runbook, which follows [Backup's restore steps](backup-and-recovery.md#restore): the unit's initial root credentials on the empty directory, the import as root for the `STRICT` line, and an import that exits non-zero treated as a failed restore, started again on an empty directory, never carried on to `verify` | B1 | `deploy/launchd/com.alancruz.muster-backup.plist`, `deploy/backup/p7*`, `docs/runbook.md` | build |
| B3 | backup | Event archive and retention job, with the store's archive operation (a contract change). Its delete covers only events older than the 365-day retention, by a cut-off from `musterd`'s clock taken before it deletes, and it is the only delete the schema's `append_only` guard allows; changing the retention changes the guard in the same migration ([Backup](backup-and-recovery.md#event-retention)) | B1 | `deploy/backup/archive*`, `crates/muster-store/src/archive.rs` | quick |
| O1 | ops | systemd units (`muster-surreal` after time sync, with a stop timeout, its initial root credentials through `LoadCredential=` and the wrapper `muster-surreal-start`, never `--password`, `MemoryMax=768M` with the cache and memtable sizes on the data path, `Restart=on-failure`, and `--no-defaults` and `--deny-http=mcp,graphql,gql,key,signup,api,bucket` beside the other capability flags: [Operations](operations.md#services-on-the-pc); `musterd` with `RestartPreventExitStatus=78`, a `MemoryMax=1136M` of its own (N9: what SurrealDB's `768M` leaves of the 2 GB) and hardened as [Operations](operations.md#services-on-the-pc) says: `StateDirectory=musterd`, no `PrivateTmp=`, `-`-prefixed `ReadWritePaths=`; and a check, run on the PC under that unit, that it reaches Tailscale's LocalAPI socket `/var/run/tailscale/tailscaled.sock` for WhoIs ([Security](security.md#who-can-reach-what)) and that `musterd admin token rotate` writes `~/.local/state/musterd/machine-tokens.toml`), the install steps (lingering included, and `mkdir -p ~/.claude/rex-agent`), `cargo xtask deploy` (stop `musterd`, migrate, start it, wait for `/readyz`: [Operations](operations.md#install-and-update)), setup with `musterd admin define-users`, the fallback launchd units | Gate 1 | `deploy/systemd/muster-surreal.service`, `deploy/systemd/muster-surreal-start`, `deploy/systemd/musterd.service`, `deploy/launchd/com.alancruz.musterd.plist`, `xtask/src/deploy.rs` | build |
| O2 | ops | `muster doctor` and `GET /v1/doctor` (the Gate 0 checks included: lingering, `243/CREDENTIALS`, the clock against the feed, Tailscale key expiry; the schema definitions against S1b's expected ones, and, while the server is down, the unit's status 78 with the drift from the journal: [Operations](operations.md#health-and-observability)), `/metrics` | Gate 1 | `crates/musterd/src/{doctor,metrics}.rs`, `crates/muster/src/commands/doctor.rs` | build |
| X1 | safety | The fault-injection suite ([Testing](testing.md#fault-injection)) | Gate 1 | `crates/musterd/tests/faults.rs` | deep |

**Gate 2 passes** when the fault-injection suite passes and the first restore onto the Mac has been done by hand.

## Phase 3: rex-agent integration

`rex-agent` is one Python file, so this phase runs in **one lane** (no parallel edits to it), while the notifier is built beside it.

| Id | Task | Depends on | Owns | Role |
| --- | --- | --- | --- | --- |
| R1 | `spawn --task` and `--next`; `MUSTER_AGENT`, and `MUSTER_TASK` with `MUSTER_TOKEN`, since the CLI sends the token only for that task ([CLI and API](cli-and-api.md#commands)); the brief built from the task (its template a contract change in `muster-core`) | Gate 2 | `rex-agent` | build |
| R2 | Renewal from hooks and timers; release on close and on worker death; revive | R1 | `rex-agent` | build |
| R3 | The Codex watcher: `DONE` and `BLOCKED` markers, lease renewal | R2 | `rex-agent` | build |
| R4 | The notifier (change feed with the overlap and the set of delivered stamps, cursor, batching as a `muster-core` rule, the "became ready" scan), subscriptions and `muster watch`, `GET /v1/stream`; P0.4's load test with a restart on a clock that is behind, and the stamp-to-visible measurement on the PC's disk, which with `sync=every` includes each commit's disk sync ([review N4](reviews/surrealdb-docs.md#notes)); the `expired` notices a restore's `expire-all --direct` never sends (issue #25, [review N3](reviews/surrealdb-docs.md#notes)); and what resumes the stream through `Last-Event-ID`: the SSE `id`, which is the event's id and what a standard SSE client sends back, or `StreamItem.cursor`, which `StreamItem`'s doc and `openapi.yaml` name (D4's finding 7) | Gate 2 | `crates/musterd/src/{notifier,stream}.rs`, `crates/muster/src/commands/watch.rs` | deep |
| R5 | A task column in `rex-agent status` and `peers`, dropping repeated notices by event id; the skill updated on both machines | R3, R4 | `rex-agent`, the skill | quick |

**Gate 3 passes** when one real project has run end to end with three workers across both machines.

## Phase 4: scale and convenience

Independent tasks, run in parallel as capacity allows: `import`, from Muster's export, from Beads and from markdown plans (`importTasks`' body in `openapi.yaml` describes only Muster's export lines, so `?from=beads` needs a schema of its own: D4's finding 6), `graph`, `rex-agent fanout`, the Rex agent picker's task title, and the load test at full scale, which measures N9 at 2 GB, SurrealDB under its `MemoryMax=768M` (its share until the search method is decided) and `musterd` under its `MemoryMax=1136M` ([Operations](operations.md#services-on-the-pc)), and S6's per-word search at N4's scale. **Gate 4 passes** when N4 and N9 are met.

Open items, for this phase and not before ([Risks](risks.md#open-questions)).

Deferred from v1 at Gate A:

- **Epics that close themselves** (`create --auto-close`): when the last subtask closes, the system closes the epic. It needs a system close as `done`, a field and a flag, and its own write-skew rule (two subtasks closing at once each see the other open).
- **A per-project limit on tasks in progress**: it would serialize every claim in the project on one counter record, so the 20-agent race would see exit 5.

If growth ever calls for it:

- **Long-closed tasks:** keep them out of the search index (still shown by id), or archive them like events. It would be a deliberate change to "tasks are never deleted", decided then.

Seven ideas from Jira and Linear, approved by the user on 2026-11-24 as open items, each a contract change to decide in this phase:

- **Triage:** a task an agent creates starts as `proposed` until the orchestrator accepts it. Creating a task also gives duplicate hints: similar open or closed tasks, found by search.
- **Routing:** a task's `requires:` tags (a machine or a capability), which `claim --next` honours (today `muster claim` with no id). `ready` also holds back a task whose file hints overlap those of a task in progress.
- **`muster ask` and `muster answer`:** a worker asks a question on its task and the orchestrator answers it. The question shows as waiting.
- **Owner and holder:** who asked for a task (the owner) is kept apart from who holds its lease (the holder), so notices go to the owner.
- **Close gates:** closing a task can create its audit task automatically and require evidence. Decided: `musterd` never calls GitHub; the orchestrator records the evidence after a merge (`merge-when-valid.sh` runs `muster close <id> --evidence pr=<n>,merge=<sha>`), and Muster checks only the evidence's shape.
- **A "no progress" notice,** separate from lease expiry: for a worker that renews its lease but records nothing for a set time.
- **Budgets:** a time budget and a token budget per task, and the actual cost recorded at close.

## Roles

`rex-agent models` prints the current guide. Muster's defaults: `deep` = Opus 5.5 at high effort; `build` = Sonnet 5.5 at high effort; `quick` = Haiku 5.5 at xhigh effort.
