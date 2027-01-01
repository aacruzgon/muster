---
name: muster-dev
description: >-
  How to work ON Muster, this repository (musterd, the muster CLI, their crates, docs and
  deployment), on this deployment's Mac and Debian PC: where things live, local checks (cargo
  fmt and targeted tests under mac-cargo-lock) versus CI's, draft pull requests early, real SurrealDB 4.0.1 in tests, never the live database, scratch servers on the PC, signed
  Conventional Commits, labels (contract and breaking), the audit
  status and the merge rule, deploys with cargo xtask deploy, and the known traps. Use when
  building, testing, reviewing, auditing, merging or deploying a change to Muster, or writing a
  worker's task and notes for one. - Trigger for: work on Muster, musterd, muster-store, muster-core,
  muster-testkit, open a PR on muster, CI failed, mac-cargo-lock,
  MUSTER_SURREAL_BIN, scratch server, audit status, merge the PR, breaking label, openapi
  fails, contract label, procedures/pr.toml, merge-pr, cargo xtask deploy, install-pc.sh, text file busy, required status
  checks are expected, too_many_lines.
---

# Working on Muster

Muster's own work runs on Muster: a task (with no GitHub issue), a worker in its own worktree,
a pull request that names it, an audit by another agent, a merge by the orchestrator. The `muster` skill
covers the task side (claiming, notes, exit codes); this one covers the code side. The repo's
docs are the source of truth, and this skill links to them.

| Topic | Read |
| --- | --- |
| Checks, CI, labels, the audit status, the merge rule | [references/pull-requests.md](references/pull-requests.md), then [Pull requests and CI](../../../docs/development/pull-requests.md) |
| The Mac and the PC, scratch servers, deploys | [references/machines.md](references/machines.md), then [Operations](../../../docs/operations.md) |
| House style (types, errors, tests, commits) | [Rust house style](../../../docs/development/rust-style.md) |
| How changes are audited | [Audit procedure](../../../docs/development/audit.md) |
| Personal and setup details: the placeholders, the check, the private list | [Privacy](../../../docs/development/privacy.md) |
| What the tests prove and against what | [Testing](../../../docs/testing.md) |
| Which task comes next and which files each owns | [Roadmap](../../../docs/roadmap.md) |

## Where things live

| Path | What |
| --- | --- |
| `crates/muster-core` | Domain types and rules as pure functions; no I/O, no clock |
| `crates/muster-store` | The `Store` trait and its SurrealDB implementation; the only crate that names `surrealdb` |
| `crates/muster-api` | `/v1` types; the source of `openapi.yaml` |
| `crates/musterd` | The server and `musterd admin` |
| `crates/muster` | The CLI (synchronous, `ureq`; never depends on `muster-store`) |
| `crates/muster-testkit` | Test support: `MemStore`, `ScratchServer`, `FaultProxy`, `script::write_executable` |
| `xtask/` | `cargo xtask openapi` (regenerates `openapi.yaml`) and `cargo xtask deploy` |
| `schema/` | Migrations (`schema/migrations/`) and `expected.json`, the schema the binary checks at startup |
| `tests/golden/` | The CLI's `--json` goldens, one per command and per exit code |
| `procedures/` | This repository's procedure: `pr.toml`, a code task from claim to merge, and `pr-audit.md`, its audit's brief ([Procedures](../../../docs/procedures.md#the-pr-lifecycle)) |
| `tools/` | `rex-agent`, `merge-pr` and other scripts, with their tests ([Tools](../../../tools/README.md)) |
| `deploy/` | systemd units, `install-pc.sh`, the Mac fallback and the backups |
| `docs/` | Design, contracts, operations, [ADRs](../../../docs/decisions/), the [roadmap](../../../docs/roadmap.md) |

Two machines ([machines.md](references/machines.md)): the **Mac**, where the orchestrator and
most workers run and deploys start, and the **Debian PC**, which runs
the live SurrealDB and `musterd`. CI runs on neither, but on GitHub-hosted runners, Linux and macOS.

## Hard rules

The standing rules (no kill by pattern, no merge or push to `main`, never the live database,
no `sudo`, signed Conventional Commits with no AI attribution, no secrets, no personal or setup
details, heavy cargo only under `mac-cargo-lock`, stay inside your task's files) are in
[AGENTS.md](../../../AGENTS.md), which every agent has already read. This skill doesn't repeat
them; it says how to do the work they govern.

## A worker's change, start to finish

1. **Branch and worktree:** `agent/<name>`, in the worktree `rex-agent spawn -w` made; its first
   prompt names the branch and the push command (`spawn --task -w` adds that line for Claude,
   Codex and agy workers).
2. **First commit that builds → push and open a draft PR at once**, so CI runs on every push:
   `git push origin HEAD:agent/<name>`, then `gh pr create --draft --base main` with the
   template's body, a [rule 20](../../../docs/development/rust-style.md#commits) title and the
   [labels](references/pull-requests.md#labels).
3. **On the Mac run only** `cargo fmt --all --check` and targeted tests of what you changed,
   `mac-cargo-lock cargo test -p <crate> <filter>`. CI runs the workspace-wide `cargo test`,
   `cargo clippy`, `cargo doc` and `cargo deny`. Heavier work that CI can't do (a migration on a
   copy of real data, strace proofs, load runs, anything that needs the PC's own setup) runs on
   the PC, on scratch ports and directories, at low priority, never against the live server
   ([what runs where](references/pull-requests.md#checks)).
4. **Read CI and fix what fails:** `gh pr checks <n>`, `gh run view <run> --log-failed`.
5. **Record progress on the task** (`muster note "$MUSTER_TASK"`), including the PR number.
6. **When the work is done and CI is green:** finish the PR body, `gh pr ready <n>`, which starts
   the macOS run (`check-macos`, required; a draft skips it), fix what fails there, note the
   PR's number on the task and report, as [AGENTS.md](../../../AGENTS.md#always) says. The
   orchestrator closes the task after the merge (`rex-agent close NAME --done`). **If the task
   follows the `pr` procedure**, pass its `build` step instead of noting the number, without
   waiting for CI; the run closes the task
   ([commands](references/pull-requests.md#a-task-that-follows-the-pr-procedure)).

## Audit and merge, in one paragraph

The audit is a Muster task (`Audit PR #N: ...`, [audit tasks](../../../docs/development/audit.md#audit-tasks)).
An auditor (a worker that didn't write the change) audits the head,
reading CI's results and running the PC's heavier checks when the audit needs them. It pushes
fixes with tests, comments its report (`rex-agent comment`, never `gh pr comment`), and sets the `audit` commit status on the head it
audited. Any later push leaves the new head unaudited, so it needs a re-audit; the orchestrator
never sets `audit` itself. The orchestrator merges with `gh pr merge <n> --merge` only when
every CI run on the head is `success` or `skipped`, `gh pr checks` shows `check`, `check-macos`,
`deny`, `links` and `openapi` passing (not `skipping`), `audit` is `success` from the account (not `github-actions[bot]`)
on that head with the report on the PR, no must-fix finding is open, and nothing waits on the
user. For a task that follows the `pr` procedure, the auditor also gives its verdict to Muster and
the orchestrator merges with `tools/merge-pr`, which asks the run's gate first and records the merge, which closes the task. Details and commands: [references/pull-requests.md](references/pull-requests.md#audit-and-merge).

## Deploys

From the Mac's main checkout, on a clean, up-to-date `main`, and **only with the user's
approval for that deploy**, with the PC's SSH name in `MUSTER_DEPLOY_HOST`:
`cargo xtask deploy --dry-run`, then `cargo xtask deploy`, once `main`'s macOS run for that commit
is green: the Mac's `musterd` comes from it, and is never built on the Mac. It
replaces binaries and migrates, never units. A change to a unit needs
`sudo bash deploy/install-pc.sh` on the PC, which the user types
([machines.md](references/machines.md#deploys)).

## Known traps

| Symptom | Cause and fix |
| --- | --- |
| A test's stand-in script fails with `ETXTBSY`, "text file busy" (Linux, CI) | A thread spawning a child copied the file's write descriptor. Write scripts with `muster_testkit::script::write_executable`, never `std::fs::write` + chmod (#161) |
| Merge refused: "N of 6 required status checks are expected" | The required checks' run is missing or superseded on the head. `gh pr update-branch <n>` starts a fresh `pull_request` run; the new head then needs a re-audit (#158, #160) |
| `starts_answers_a_query_and_is_gone_after_drop` fails on the Mac | `/proc` read in the test (#93), fixed on `main` in #137: merge `origin/main` into an older branch |
| `links` fails with "Personal detail" | A line, path, commit message, title or body of the pull request has a real address, name or home path. Write [a placeholder](../../../docs/development/privacy.md#placeholders) and push: re-running the job reads the old title and body. A pushed message can't be changed: [tell the orchestrator](../../../docs/development/privacy.md#the-check) |
| clippy `too_many_lines` on a long test | Split the test, or `#[expect(clippy::too_many_lines, reason = "...")]`, never `#[allow]` ([rule 2](../../../docs/development/rust-style.md#structure)) |
| `openapi` fails after a `/v1` change | Regenerate with `cargo xtask openapi`. Since Gate 3 no label lets a break in `/v1` through: keep the change additive, or it ships as a new version beside `/v1` ([Versioning](../../../docs/versioning.md#cli-and-server-compatibility)) |
| A scratch server's `admin migrate` refuses: "the admin socket lock for /run/user/<uid>/musterd/admin.sock is held" | It found the live `musterd`, whatever `XDG_RUNTIME_DIR` says. Never stop the live server or work around the guard: migrate in a unit with an empty `/run/user/<uid>` ([Testing](../../../docs/testing.md#a-scratch-server-by-hand)) |
| A server test is skipped locally | No SurrealDB found. Set `MUSTER_SURREAL_BIN` to a 4.0.1 binary; `MUSTER_REQUIRE_SURREAL=1` makes a skip a failure, as in CI ([Testing](../../../docs/testing.md#fault-injection)) |
| The Mac crawls during builds | Too many builds at once (18 GiB). Wrap every build in `mac-cargo-lock` (two shared slots) |
| P7 fills during Mac builds | Check that `cargo --version` is the one `rust-toolchain.toml` pins: Homebrew's `cargo` comes first on `PATH` and ignores the pin, so a `brew install` that pulls in `rust` makes every worktree build everything again beside what it has (#460). Read free space from `df -h /Volumes/P7`, not `du` ([machines.md](references/machines.md#the-mac)) |
