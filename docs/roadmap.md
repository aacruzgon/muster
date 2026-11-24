# Development roadmap

Muster is built by parallel `rex-agent` workers, each on its own branch and worktree, with every merge audited ([audit procedure](development/audit.md)). The order puts correctness before convenience: the docs are audited before any code is written, claims are proven atomic before any agent depends on them, and backups are proven restorable before real work lives in Muster.

Nothing in a phase starts before the previous gate passes. Within a phase, tasks in different **lanes** run at the same time; tasks in one lane run in order.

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

- **One task, one worker, one branch.** `rex-agent spawn --worktree --role <role>` with the task's brief. Branches are `agent/<task-id>`, for example `agent/s4-claim`. Each task ends in a pull request; nothing is pushed to `main` ([pull requests and CI](development/pull-requests.md)).
- **Lanes own files.** A lane's tasks touch only that lane's files (the "Owns" column), so parallel branches don't conflict. A task that must touch another lane's file says so in its brief, and the orchestrator sequences it.
- **Contracts first.** The types in `muster-core`, the `Store` trait in `muster-store` and the API types in `muster-api` are declared and audited before Phase 1 ([Gate A](#gate-a-the-docs-are-audited)). Lanes build against them, so the server and CLI lanes don't wait for the database: they use **T0**, an in-memory `Store`, until S6 lands.
- **A contract change is its own task.** Changing a shared type or the `Store` trait mid-phase is a small task of its own, merged first; the lanes then rebase.
- **Roles** ([below](#roles)): `deep` (Opus, high) for the store's transactions, concurrency, audits and design-heavy tasks; `build` (Sonnet, high) for well-specified server, CLI and test work; `quick` (Haiku, xhigh) for mechanical work (fixtures, goldens, renames).
- **Every merge is audited.** The audit is a separate `deep` worker that didn't write the code. It posts its report on the pull request and sets the required `audit` status on the head it audited. Must-fix findings are fixed on the branch and re-audited before the orchestrator merges, one pull request at a time.
- **At most 4 implementation workers at once**, plus their auditors, so reviews keep up and the machines aren't saturated by parallel `cargo` builds.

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

Nine independent checks ([open question 7](risks.md)), one small worker each, all at once. Each writes its finding to `docs/spikes/<id>.md` with the commands run and their output; none touches the live system.

| Id | Check | Where | Role |
| --- | --- | --- | --- |
| P0.1 | Array record ids `task:['uwb', 17]` and range scans | SurrealDB 4.0.1 in a scratch dir | quick |
| P0.2 | A `FULLTEXT` index over `title, body`, and one on notes | scratch SurrealDB | quick |
| P0.3 | The role `surreal export` needs | scratch SurrealDB | quick |
| P0.4 | `CHANGEFEED`, `SHOW CHANGES ... SINCE` from a saved versionstamp, across a restart | scratch SurrealDB | build |
| P0.5 | One-record commit conflicts under 20 concurrent writers, through the Rust SDK | scratch SurrealDB, the PC | deep |
| P0.6 | A named `ALTER FIELD ... MIGRATE` run twice | scratch SurrealDB | quick |
| P0.7 | `LoadCredential=` in a systemd user unit | the PC, a test unit | build |
| P0.8 | Tailscale WhoIs from a non-root process | the PC | quick |
| P0.9 | Binding the tailnet address with `IP_FREEBIND` before Tailscale is up | the PC, a test program | build |

**Gate 0 passes** when each spike's finding is recorded and any design change it forces is applied to the docs (and re-audited if it touches a contract).

## Phase 1: server and CLI core

Four lanes. Their tasks, in order within each lane:

| Id | Lane | Task | Depends on | Owns | Role |
| --- | --- | --- | --- | --- | --- |
| T0 | tests | In-memory `Store` (`MemStore`) that follows the core's rules, for the server and CLI lanes | Gate 0 | `crates/muster-testkit/src/mem.rs` | build |
| S1 | store | Schema `0001_init.surql`, the migration runner, `muster admin migrate` (store side) | Gate 0 | `schema/`, `crates/muster-store/src/{schema,migrate}.rs` | deep |
| S2 | store | Reads: `ready`, `task`, `tasks`, `links`, `notes`, `events` | S1 | `crates/muster-store/src/read.rs` | build |
| S3 | store | Creates, edits, links: numbering, cycle check, `counter:graph` | S1 | `crates/muster-store/src/write.rs` | deep |
| S4 | store | Claims: claim, renew, release, expiry; `claim_epoch`, `last_claim`, the `request` table | S3 | `crates/muster-store/src/claim.rs` | deep |
| S5 | store | Close, block, unblock, reopen, defer, notes; dependant `rev` bumps | S4 | `crates/muster-store/src/lifecycle.rs` | deep |
| S6 | store | `search`, `changes_since`, projects, subscriptions, agents | S2 | `crates/muster-store/src/{feed,meta}.rs` | build |
| D1 | server | `musterd` skeleton: config, auth (token, Tailscale peer), headers, problem mapping, `/healthz`, `/readyz` | Gate 0 | `crates/musterd/src/{main,config,auth,error}.rs` | build |
| D2 | server | `/v1` routes over the `Store` trait, idempotency keys, against T0 | D1, T0 | `crates/musterd/src/routes/` | build |
| D3 | server | The reaper, and `musterd` on the real store | D2, S4 | `crates/musterd/src/reaper.rs` | build |
| D4 | server | `cargo xtask openapi`, the committed `openapi.yaml`, the CI drift and oasdiff checks | D2 | `xtask/`, `openapi.yaml`, CI | build |
| C1 | CLI | Config, HTTP client, retries with idempotency keys, exit codes | Gate 0 | `crates/muster/src/{config,client}.rs` | build |
| C2 | CLI | Every command, against `musterd` over T0 | C1, D2 | `crates/muster/src/commands/` | build |
| C3 | CLI | `--json` goldens and `muster schema` | C2 | `crates/muster/tests/`, `tests/golden/` | quick |
| T1 | tests | `muster-testkit`: throwaway SurrealDB, the fault proxy | Gate 0 | `crates/muster-testkit/src/{surreal,proxy}.rs` | build |
| T2 | tests | The concurrency suite ([Testing](testing.md#the-concurrency-tests-in-detail)) | T1, S5 | `crates/muster-store/tests/concurrency.rs` | deep |
| T3 | tests | API contract tests against `openapi.yaml` | D4 | `crates/musterd/tests/contract.rs` | build |

Up to four workers run at once: at the start, S1, D1, C1 and T0 (or T1). The store lane is the critical path (S1 to S5), so its tasks get `deep` workers and are audited as soon as each one finishes.

**Gate 1 passes** when the claim-race and racing-link tests pass against the real server (T2), and N2 and N3 latency are met from the Mac.

## Phase 2: leases, safety and backups

Three lanes:

| Id | Lane | Task | Depends on | Role |
| --- | --- | --- | --- | --- |
| B1 | backup | Hourly export, `restore-test`, encryption, manifests, retention | Gate 1 | build |
| B2 | backup | The P7 copy job (launchd), the weekly decrypt drill, the restore runbook | B1 | build |
| B3 | backup | Event archive and retention job | B1 | quick |
| O1 | ops | systemd units, `muster admin deploy`, the `muster_admin` user | Gate 1 | build |
| O2 | ops | `muster doctor`, `/metrics` | Gate 1 | build |
| F1 | safety | The fault-injection suite ([Testing](testing.md#fault-injection)) | Gate 1 | deep |

**Gate 2 passes** when the fault-injection suite passes and the first restore onto the Mac has been done by hand.

## Phase 3: rex-agent integration

`rex-agent` is one Python file, so this phase runs in **one lane** (no parallel edits to it), while the notifier is built beside it.

| Id | Task | Depends on | Role |
| --- | --- | --- | --- |
| R1 | `spawn --task` and `--next`; the brief built from the task | Gate 2 | build |
| R2 | Renewal from hooks and timers; release on close and on worker death; revive | R1 | build |
| R3 | The Codex watcher: `DONE` and `BLOCKED` markers, lease renewal | R2 | build |
| R4 | The notifier and subscriptions in `musterd` (change feed, batching) | Gate 2 | deep |
| R5 | A task column in `rex-agent status` and `peers`; the skill updated on both machines | R3, R4 | quick |

**Gate 3 passes** when one real project has run end to end with three workers across both machines.

## Phase 4: scale and convenience

Independent tasks, run in parallel as capacity allows: import from Beads and markdown plans, `graph`, `rex-agent fanout`, the Rex agent picker's task title, and the load test at full scale. **Gate 4 passes** when N4 and N9 are met.

## Roles

`rex-agent models` prints the current guide. Muster's defaults: `deep` = Opus 5.5 at high effort; `build` = Sonnet 5.5 at high effort; `quick` = Haiku 5.5 at xhigh effort.
