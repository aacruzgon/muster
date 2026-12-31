# Muster documentation

Muster is a shared task queue for coding agents: one SurrealDB server, on any Linux or macOS host, atomic claims from any machine that reaches it, and claims kept alive by whatever runs the agent, `rex-agent` most deeply. No guarantee depends on Rex, on Tailscale or on one host ([Muster without Rex](without-rex.md)). This deployment runs it for the Claude Code and Codex agents on the Mac and the Debian PC, with the server on the PC, reached over Tailscale.

Start with the [overview](overview.md). The docs were first written as one design document on 2026-11-23 and split into these files when the repository was created; from then on they are kept here, beside the code.

## Design

| Document | Covers |
| --- | --- |
| [Overview](overview.md) | Goals, non-goals, the parts and one claim end to end |
| [Requirements](requirements.md) | Functional (F1–F19) and non-functional (N1–N9) requirements |
| [Data model](data-model.md) | Tables, edges, the schema sketch, rules the schema can't express |
| [Task lifecycle](lifecycle.md) | Statuses, transitions, who may make each |
| [Concurrency and consistency](concurrency.md) | Atomic claims, write skew, leases, retries, idempotency |
| [CLI and API](cli-and-api.md) | Commands, exit codes, the OpenAPI contract |
| [Search index](search-index.md) | The tantivy index `musterd` keeps for `muster search`: its analyzer (SurrealDB's), ranking, the note cap, building it, recovery, measured at N4 |
| [Notices](notices.md) | Who is told what: the holder and subscribers, notice kinds, `health` notices, the inbox, fetching, push adapters, delivery guarantees |
| [Procedures](procedures.md) | *Accepted, partly built* ([ADR 0010](decisions/0010-procedures.md); the UI is still to come): a declared graph of steps inside a task, whose gates `musterd` enforces, starting with the PR lifecycle |
| [The living roadmap](living-roadmap.md) | *Accepted, its contract, store and server built* ([ADR 0013](decisions/0013-living-roadmap.md)): a project's plan as its epic tree in a kept order, how it changes, how agents use it, and where the plan and the work disagree |
| [CI results as events](ci-events.md) | *Phase 1 is built* ([ADR 0012](decisions/0012-ci-results-as-events.md)), and the user installs it. A reporter that turns GitHub's check results into a run's evidence, so agents get a notice instead of polling, and people's comments on a pull request into notes; and a sketch of an optional webhook listener |
| [Duplicate tasks](duplicate-tasks.md) | *Partly built* (`close --duplicate-of`, `merge-pr --also-closes`, and the server's side of the warning): a warning when a new task looks like one the project has, `close --duplicate-of`, and `merge-pr --also-closes` for other tasks a merge finishes |
| [rex-agent integration](rex-agent-integration.md) | Spawning from tasks, worker events, what `rex-agent` does with notices |
| [Quick start on macOS](quickstart-macos.md) | One Mac, your own server, no sudo: install, a first task closed by an agent, the UI, upgrade, backups and restore, uninstall |
| [Known limits](known-limits.md) | What Muster doesn't do, or does only with some work of yours, and how to report a bug |
| [Muster without Rex](without-rex.md) | A quick start on one machine, claiming and renewing by hand, `muster run`, Claude Code hooks, Codex, and what is lost without Rex |
| [Multi-machine topology](topology.md) | The peer-check modes and their binds, this deployment's addresses and ports, what happens when something is down |
| [Security](security.md) | Trust boundary, each peer-check mode's threat model, tokens, compressed bodies, SurrealDB credentials, data |
| [Deployment and operations](operations.md) | Services, configuration, health, metrics, the doctor's checks, the health timer and the watchdog, install |
| [Backup and recovery](backup-and-recovery.md) | Exports, the P7 copy, restore, drills, retention |
| [Runbook](runbook.md) | Installing the P7 copy job, restoring onto the Mac or the PC, the restore drill log |
| [Versioning and migrations](versioning.md) | SurrealDB upgrades, schema migrations, API compatibility |
| [Testing strategy](testing.md) | Test layers, the concurrency tests, fault injection |
| [UI design](ui/DESIGN.md) | The supervisory UI: principles, thirteen wireframes, what the API would need |
| [The UI app](ui/README.md) | `muster-ui`: running it in a pane, PNGs, snapshots, what it shows and what it can't yet |
| [Repository layout](repository.md) | Crates, dependencies, choices behind the layout |
| [Development roadmap](roadmap.md) | Gates, phases and the parallel lanes for `rex-agent` workers |
| [Risks and open questions](risks.md) | What could go wrong, what is undecided |
| [Personal and setup details](development/privacy.md) | What must never be committed or posted, the placeholders to use instead, and the check |
| [Sources](sources.md) | External material the design relies on |

## Decisions

| ADR | Decision |
| --- | --- |
| [0001](decisions/0001-build-own-tracker-on-surrealdb.md) | Build our own tracker on SurrealDB, hosted on the Debian PC |
| [0002](decisions/0002-openapi-3-2-contract.md) | The HTTP API is an OpenAPI 3.2 contract, generated from the Rust types |
| [0003](decisions/0003-claims-are-leases-with-epochs.md) | Claims are leases with a token and an epoch |
| [0004](decisions/0004-notifications-from-the-change-feed.md) | Notifications are read from SurrealDB's change feed |
| [0005](decisions/0005-surrealdb-review-decisions.md) | What the SurrealDB documentation review changed: the editor role stated and guarded, the root user from the unit, a `STRICT` database with guards, all-words search, deploys that stop `musterd`, bounded memory and transactions |
| [0006](decisions/0006-notices-inbox-and-push-adapters.md) | Notices go to an inbox in the database; the holder is told automatically; push is optional, through the `rex` and webhook adapters |
| [0007](decisions/0007-muster-outside-this-setup.md) | No guarantee depends on Rex, Tailscale or one host: any Linux or macOS host, `muster run`, neutral agent names, peer-check modes; the API compresses both ways, zstd first; `/v1` ships at Gate 3 |
| [0008](decisions/0008-observability-and-health-notices.md) | Latency measured against N2 and N3, metrics and checks for quiet failures, and `health` notices from a timer in `musterd`; no Prometheus server, no tracing |
| [0010](decisions/0010-procedures.md) | *Accepted, partly built:* a task may follow a procedure, a versioned graph of steps whose gates `musterd` enforces in the task's transaction; agent work in it (an audit) is a task of its own, outside facts (CI, merges) are reported evidence, and the first procedure is the PR lifecycle |
| [0011](decisions/0011-connection-helper.md) | One `muster helper` per user and machine keeps connections to a remote `musterd` open for every `muster` command; the CLI keeps the retries, keys and deadlines, and goes directly whenever the helper can't serve it |
| [0012](decisions/0012-ci-results-as-events.md) | *Proposed:* CI results reach a run as evidence from a client, `muster report github`, which GitHub's events wake, and people's comments reach its task as notes; a webhook listener outside `musterd` is only sketched, and not built now |
| [0013](decisions/0013-living-roadmap.md) | *Accepted, its contract, store and server built:* the roadmap is the project's epic tree under a root the project names, ordered by a rank on each task; gates are advisory, drift is computed, and the document's live part is generated from Muster |

## Phase 0 spikes

Nine checks run against SurrealDB 4.0.1, systemd and Tailscale before any code, each with its commands and output: [P0.1](spikes/p0-1.md) to [P0.9](spikes/p0-9.md), listed with their verdicts in the [roadmap](roadmap.md#phase-0-spikes), and [Gate 0's load of the completed schema sketch](spikes/gate-0-schema.md). [Gate 1's latency measurement](spikes/gate-1-latency.md) checks N2 and N3 from the Mac and the PC at N4's scale, and [`ready` across every project](spikes/ready-everywhere.md) finds where that query's time went and records the fix.

## Phase 4 spikes

[The Rex pane graphics spike](spikes/ui-kitty-pane.md), for the UI's first option: a native Rust app drawing in a Rex pane with the kitty graphics protocol, measured against Rex's server at 60 Hz and 120 Hz (2026-11-26, and again on Rex 1.0.1 on 2026-12-25; its code was throwaway and lives outside the repository).

[The Verus formal verification trial](spikes/verus-trial.md), porting Muster's lease rules into a standalone Verus crate with proptest equivalence against `muster-core` (2026-12-20; dropped the trial crate and kept the report, with the code preserved at commit `1fdb3470`).

## Reviews

| Review | Covers |
| --- | --- |
| [SurrealDB documentation](reviews/surrealdb-docs.md) | The official manual read against every SurrealDB claim in the design, with tests on 4.0.1; its decisions are [ADR 0005](decisions/0005-surrealdb-review-decisions.md) |

## Development

| Document | Covers |
| --- | --- |
| [Rust house style](development/rust-style.md) | The rules every crate follows, adapted from uwb-positioning |
| [Audit procedure](development/audit.md) | How code and doc audits run as `rex-agent` workers, and their reports |
| [Pull requests and CI](development/pull-requests.md) | How every change reaches `main`: the ruleset, the CI jobs, who opens, audits and merges |

## Code and docs

The docs describe; the code declares. Type names in these docs are declared in the crates: `muster-core` (identifiers, `Task`, `TaskState`, `Status`, the `transition`, `assess`, `decide_claim`, `check_holder`, `decide_renewal`, `decide_expiry`, `decide_expire_all` and `decide_holder_action` rules, `check_clock`, `Versionstamp`, `SearchText`, `ExitCode`), `muster-store` (the `Store` trait), `muster-api` (every request, response, view and problem type, and `OPERATIONS`), `muster` (the CLI's commands) and `musterd` (`musterd admin`). Where a doc and a declaration disagree, that is a finding for the next audit.
