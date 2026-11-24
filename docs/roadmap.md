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
- **Shared files.** The root `Cargo.toml` and `Cargo.lock`, each crate's `Cargo.toml` and `muster-testkit/src/lib.rs` belong to W0, which adds every Phase 1 dependency before the lanes start. A later task that needs another dependency says so in its brief, and a lockfile conflict is resolved by rebasing.
- **One owner per crate root.** A crate root that several tasks add modules to belongs to one task, which declares those modules up front as empty files or stubs, so the others fill their own files and never edit the root: `muster-testkit/src/lib.rs` is W0's, `crates/muster/src/main.rs` C1's and `crates/musterd/src/{lib,main}.rs` D1's. `crates/muster-store/src/surreal.rs` is split the same way (S1's `impl Store` calling per-module functions). The one exception is D3, which edits the startup wiring in `musterd`'s `lib.rs` and `main.rs` to start `musterd` on the real store: only that wiring, after D1 has merged, and while no other task edits those files.
- **A contract change is its own task.** Changing a shared type or the `Store` trait mid-phase is a small task of its own, merged first; the lanes then rebase.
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

Nine independent checks ([open question 7](risks.md)), one small worker each, all at once. Each writes its finding to `docs/spikes/<id>.md` with the commands run and their output; none touches the live system. Gate A's audit already answered several of them from SurrealDB 4.0.1's source and language tests; the spikes confirm those answers by running the binary.

| Id | Check | Where | Role |
| --- | --- | --- | --- |
| P0.1 | Array record ids `task:['uwb', 17]` and range scans | SurrealDB 4.0.1 in a scratch dir | quick |
| P0.2 | Two `FULLTEXT` indexes, on `title` and on `body`, searched with `title @1@ $q OR body @2@ $q`, and one on notes | scratch SurrealDB | quick |
| P0.3 | `surreal export --users false` as a database viewer, and a restore that defines the users again as root; also whether an export that includes the users imports at all | scratch SurrealDB | quick |
| P0.4 | `CHANGEFEED`, `SHOW CHANGES ... SINCE ... LIMIT` from a saved versionstamp + 1, across a restart and under concurrent writers: no gaps, and cursor order is commit order | scratch SurrealDB | build |
| P0.5 | One-record commit conflicts under 20 concurrent writers, through the Rust SDK's client-side transactions | scratch SurrealDB, the PC | deep |
| P0.6 | Load the whole schema sketch (typed sub-fields, `u8`, `u32`, `set<>`, the indexes), run `BEGIN READ ONLY`, and a named `ALTER FIELD ... MIGRATE` twice and on an indexed field | scratch SurrealDB | quick |
| P0.7 | `LoadCredential=` in a systemd user unit | the PC, a test unit | build |
| P0.8 | Tailscale WhoIs from a non-root process | the PC | quick |
| P0.9 | Binding the tailnet address with `IP_FREEBIND` before Tailscale is up | the PC, a test program | build |

**Gate 0 passes** when each spike's finding is recorded and any design change it forces is applied to the docs (and re-audited if it touches a contract).

## Phase 1: server and CLI core

Four lanes, after one workspace task. Their tasks and what each depends on:

| Id | Lane | Task | Depends on | Owns | Role |
| --- | --- | --- | --- | --- | --- |
| W0 | workspace | Every Phase 1 dependency in the workspace and crate manifests; `muster-testkit` depends on `muster-store`. `muster-testkit/src/lib.rs` declares T0's, T1's and T2's modules up front (`mem`, `surreal`, `proxy`, `history`), each an empty file, so those tasks never edit it | Gate 0 | root `Cargo.toml`, `Cargo.lock`, `crates/*/Cargo.toml`, `crates/muster-testkit/src/lib.rs` | quick |
| T0 | tests | In-memory `Store` (`MemStore`) that follows the core's rules, idempotent replay included, for the server and CLI lanes | W0 | `crates/muster-testkit/src/mem.rs` | build |
| S1 | store | Schema `0001_init.surql`, the migration runner (`musterd admin migrate`, store side), the `request` table, and a full `impl Store` in `surreal.rs` whose methods call per-module functions that start as stubs | W0 | `schema/`, `crates/muster-store/src/{lib,surreal,schema,migrate,request}.rs` | deep |
| S2 | store | Reads: `ready`, `task`, `tasks`, `links`, `notes`, `events`, `status` | S1 | `crates/muster-store/src/read.rs` | build |
| S3 | store | Creates, edits, links: numbering, cycle check, `counter:graph`, both ends' `rev` | S1 | `crates/muster-store/src/write.rs` | deep |
| S4 | store | Claims: claim, renew, release, expiry; `claim_epoch`, `last_claim` and how it ended | S3 | `crates/muster-store/src/claim.rs` | deep |
| S5 | store | Close, block (with `--force`), unblock, reopen, defer, notes; dependant `rev` bumps | S4 | `crates/muster-store/src/lifecycle.rs` | deep |
| S6 | store | `search`, `changes_since`, `deferrals_ended`, projects, subscriptions, agents | S2 | `crates/muster-store/src/{feed,meta}.rs` | build |
| D1 | server | `musterd` skeleton, as a library with a thin binary: config, auth (token file, Tailscale peer), headers, problem mapping, the bind (`IP_FREEBIND`), `/healthz`, `/readyz`. Declares the `routes`, `reaper`, `cleanup` and `admin` modules (and the `admin` subcommand's dispatch), and Phase 2's `doctor` and `metrics`, as stubs, so D2, D5 and O2 never edit `lib.rs` or `main.rs`, and D3 edits only their startup wiring ([one owner per crate root](#how-parallel-work-is-organised)) | W0 | `crates/musterd/src/{lib,main,config,auth,error}.rs` | build |
| D2 | server | `/v1` routes over the `Store` trait, following `muster_api::OPERATIONS`, idempotency keys and replay, against T0 | D1, T0 | `crates/musterd/src/routes/` | build |
| D3 | server | The reaper (its decision is `muster_core::decide_expiry`), `request` row cleanup after 24 hours, agent retirement after 30 days, and `musterd` on the real store: D1's startup wiring in `lib.rs` and `main.rs`, and nothing else in those files, with no other task editing them meanwhile | D2, S4, S5, S6 | `crates/musterd/src/{reaper,cleanup}.rs`; the startup wiring in `crates/musterd/src/{lib,main}.rs` | build |
| D4 | server | `cargo xtask openapi`, the committed `openapi.yaml`, and CI's drift, `openapi: 3.2.0` and oasdiff checks | D2 | `xtask/`, `openapi.yaml`, CI | build |
| D5 | server | `musterd admin`: the admin socket, `migrate` (the `musterd` side: the subcommand, its connection as `muster_admin` and its output; the runner is S1's), `expire-all` (its decision a contract change in `muster-core`: it ends live leases too, which `decide_expiry` never does), `verify`, `restore-test`, `define-users`, machine-token storage and `token rotate` | D1, S1 | `crates/musterd/src/admin/` | build |
| C1 | CLI | Config, agent name, HTTP client, retries with idempotency keys, exit codes; `main.rs`'s dispatch to `commands`, whose `mod.rs` declares one stub module per command, Phase 2's `export` and `doctor` included | W0 | `crates/muster/src/{main,config,client}.rs`, `crates/muster/src/commands/mod.rs` | build |
| C2 | CLI | The Phase 1 commands (ready, show, list, search, create, edit, link, unlink, claim, renew, release, close, block, unblock, reopen, defer, note, project, status), against `musterd` over T0, each in the module C1 created for it; it doesn't edit `main.rs` or `commands/mod.rs` | C1, D2 | `crates/muster/src/commands/` (not `mod.rs`) | build |
| C3 | CLI | `--json` goldens and `muster schema` | C2 | `crates/muster/tests/`, `tests/golden/` | quick |
| T1 | tests | `muster-testkit`: throwaway SurrealDB, the fault proxy | W0 | `crates/muster-testkit/src/{surreal,proxy}.rs` | build |
| T2 | tests | The concurrency suite ([Testing](testing.md#the-concurrency-tests-in-detail)) and its linearizability checker | T1, S5, C2, D3 | `crates/muster-store/tests/concurrency.rs`, `crates/muster-testkit/src/history.rs` | deep |
| T3 | tests | API contract tests against `openapi.yaml` | D3, D4 | `crates/musterd/tests/contract.rs` | build |

Up to four workers run at once: after W0, S1, D1, C1 and T0 (or T1). The store lane is the critical path (S1 to S5), so its tasks get `deep` workers and are audited as soon as each one finishes. `doctor` is O2's, `export` B1's, `watch` and the stream R4's, and `import` and `graph` Phase 4's.

**Gate 1 passes** when the claim-race and racing-link tests pass against the real server (T2), and N2 and N3 latency are met from the Mac, against `musterd` and SurrealDB started by hand on the PC on a test namespace and port (the systemd units come in O1).

## Phase 2: leases, safety and backups

Three lanes:

| Id | Lane | Task | Depends on | Owns | Role |
| --- | --- | --- | --- | --- | --- |
| B1 | backup | Hourly export as `muster_backup`, `restore-test`, encryption, manifests, retention; `muster export`, `GET /v1/export` and the store's export (a contract change), for the daily JSONL copy | Gate 1 | `deploy/backup/`, `deploy/systemd/muster-backup.*`, `crates/muster-store/src/export.rs`, `crates/musterd/src/routes/export.rs`, `crates/muster/src/commands/export.rs` | build |
| B2 | backup | The P7 copy job (launchd) with its receipts, the weekly decrypt drill, the restore runbook | B1 | `deploy/launchd/com.alancruz.muster-backup.plist`, `deploy/backup/p7*`, `docs/runbook.md` | build |
| B3 | backup | Event archive and retention job, with the store's archive operation (a contract change) | B1 | `deploy/backup/archive*`, `crates/muster-store/src/archive.rs` | quick |
| O1 | ops | systemd units, `cargo xtask deploy`, setup with `musterd admin define-users`, the fallback launchd units | Gate 1 | `deploy/systemd/muster-surreal.service`, `deploy/systemd/musterd.service`, `deploy/launchd/com.alancruz.musterd.plist`, `xtask/src/deploy.rs` | build |
| O2 | ops | `muster doctor` and `GET /v1/doctor`, `/metrics` | Gate 1 | `crates/musterd/src/{doctor,metrics}.rs`, `crates/muster/src/commands/doctor.rs` | build |
| X1 | safety | The fault-injection suite ([Testing](testing.md#fault-injection)) | Gate 1 | `crates/musterd/tests/faults.rs` | deep |

**Gate 2 passes** when the fault-injection suite passes and the first restore onto the Mac has been done by hand.

## Phase 3: rex-agent integration

`rex-agent` is one Python file, so this phase runs in **one lane** (no parallel edits to it), while the notifier is built beside it.

| Id | Task | Depends on | Owns | Role |
| --- | --- | --- | --- | --- |
| R1 | `spawn --task` and `--next`; `MUSTER_AGENT`, and `MUSTER_TASK` with `MUSTER_TOKEN`, since the CLI sends the token only for that task ([CLI and API](cli-and-api.md#commands)); the brief built from the task (its template a contract change in `muster-core`) | Gate 2 | `rex-agent` | build |
| R2 | Renewal from hooks and timers; release on close and on worker death; revive | R1 | `rex-agent` | build |
| R3 | The Codex watcher: `DONE` and `BLOCKED` markers, lease renewal | R2 | `rex-agent` | build |
| R4 | The notifier (change feed, cursor, batching as a `muster-core` rule, the "became ready" scan), subscriptions and `muster watch`, `GET /v1/stream` | Gate 2 | `crates/musterd/src/{notifier,stream}.rs`, `crates/muster/src/commands/watch.rs` | deep |
| R5 | A task column in `rex-agent status` and `peers`, dropping repeated notices by event id; the skill updated on both machines | R3, R4 | `rex-agent`, the skill | quick |

**Gate 3 passes** when one real project has run end to end with three workers across both machines.

## Phase 4: scale and convenience

Independent tasks, run in parallel as capacity allows: `import`, from Muster's export, from Beads and from markdown plans, `graph`, `rex-agent fanout`, the Rex agent picker's task title, and the load test at full scale. **Gate 4 passes** when N4 and N9 are met.

Open items, deferred from v1 at Gate A and decided here, not before ([Risks](risks.md#open-questions)):

- **Epics that close themselves** (`create --auto-close`): when the last subtask closes, the system closes the epic. It needs a system close as `done`, a field and a flag, and its own write-skew rule (two subtasks closing at once each see the other open).
- **A per-project limit on tasks in progress**: it would serialize every claim in the project on one counter record, so the 20-agent race would see exit 5.

## Roles

`rex-agent models` prints the current guide. Muster's defaults: `deep` = Opus 5.5 at high effort; `build` = Sonnet 5.5 at high effort; `quick` = Haiku 5.5 at xhigh effort.
