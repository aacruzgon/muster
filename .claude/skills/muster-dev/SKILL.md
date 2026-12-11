---
name: muster-dev
description: >-
  How to work ON Muster, this repository (musterd, the muster CLI, their crates, docs and
  deployment), on this deployment's Mac and Debian PC: where things live, local checks (cargo
  fmt and targeted tests under mac-cargo-lock) versus CI's, draft pull requests early, real SurrealDB 4.0.1 in tests, never the live database, scratch servers on the PC, signed
  Conventional Commits, labels (contract, breaking and the manual openapi rerun), the audit
  status and the merge rule, deploys with cargo xtask deploy, and the known traps. Use when
  building, testing, reviewing, auditing, merging or deploying a change to Muster, or writing a
  worker's brief for one. - Trigger for: work on Muster, musterd, muster-store, muster-core,
  muster-testkit, open a PR on muster, CI failed, mac-cargo-lock,
  MUSTER_SURREAL_BIN, scratch server, audit status, merge the PR, breaking label, rerun
  openapi, contract label, cargo xtask deploy, install-pc.sh, text file busy, required status
  checks are expected, too_many_lines.
---

# Working on Muster

Muster's own work runs on Muster: a task, a GitHub issue for it, a worker in its own worktree,
a pull request, an audit by another agent, a merge by the orchestrator. The `muster` skill
covers the task side (claiming, notes, exit codes); this one covers the code side. The repo's
docs are the source of truth, and this skill links to them.

| Topic | Read |
| --- | --- |
| Checks, CI, labels, the audit status, the merge rule | [references/pull-requests.md](references/pull-requests.md), then [Pull requests and CI](../../../docs/development/pull-requests.md) |
| The Mac and the PC, scratch servers, deploys | [references/machines.md](references/machines.md), then [Operations](../../../docs/operations.md) |
| House style (types, errors, tests, commits) | [Rust house style](../../../docs/development/rust-style.md) |
| How changes are audited | [Audit procedure](../../../docs/development/audit.md) |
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
| `deploy/` | systemd units, `install-pc.sh`, the Mac fallback, backups, the CI runners and their [host budget](../../../deploy/ci-runner/HOST-CI-BUDGET.md) |
| `docs/` | Design, contracts, operations, [ADRs](../../../docs/decisions/), the [roadmap](../../../docs/roadmap.md) |

Two machines ([machines.md](references/machines.md)): the **Mac**, where the orchestrator and
most workers run and deploys start, and the **Debian PC** (`acruzgon@acruzdebian`), which runs
the live SurrealDB and `musterd` and the three CI runners.

## Hard rules

- **Never touch the live database**: not SurrealDB on the PC's `127.0.0.1:8000`, not `musterd`
  on `100.99.23.103:7070`, not `musterd admin` against them. Tests use their own throwaway
  servers; anything by hand uses a scratch server ([machines.md](references/machines.md#scratch-servers)).
- **Never `pkill`, `killall` or any kill by pattern.** Kill only a pid or unit you started.
- **Never `sudo`**, and never change either machine's system configuration (system units,
  `/etc`, network, sysctl, launchd's system domain). Print the exact command for the user instead.
- **Every commit signed** (never `--no-gpg-sign`), one concern per commit, Conventional Commits
  (`feat(store): ...`, `docs: ...`; [rule 20](../../../docs/development/rust-style.md#commits)),
  **no AI attribution** in commits or pull requests.
- **Never force-push, never push to `main`, never merge** (workers). A branch catches up by
  merging `origin/main` into it with a signed merge commit.
- **Stay inside your task's files** (the roadmap row says which); say why if you must touch another.
- **Never put a secret** in a commit, a PR, a task or a note.

## A worker's change, start to finish

1. **Branch and worktree:** `agent/<name>`, in the worktree `rex-agent spawn -w` made.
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
6. **When the work is done and CI is green:** finish the PR body (what and why, the checks,
   notes for the auditor, any design choice left to the user), `gh pr ready <n>`, and report.
   Leave the Muster task open: the orchestrator closes it after the merge
   (`rex-agent close NAME --done`).

If the docs leave a design question open, take the simplest choice that meets them and name it
in the PR as a decision for the user.

## Audit and merge, in one paragraph

An auditor (a Claude worker that didn't write the change; never Codex or agy) audits the head,
reading CI's results and running the PC's heavier checks when the audit needs them. It pushes
fixes with tests, comments its report, and sets the `audit` commit status on the head it
audited. Any later push leaves the new head unaudited, so it needs a re-audit; the orchestrator
never sets `audit` itself. The orchestrator merges with `gh pr merge <n> --merge` only when
every CI run on the head is `success` or `skipped`, `gh pr checks` shows `check`, `deny`,
`links` and `openapi` passing, `audit` is `success` from the account (not `github-actions[bot]`)
on that head with the report on the PR, no must-fix finding is open, and nothing waits on the
user. Details and commands: [references/pull-requests.md](references/pull-requests.md#audit-and-merge).

## Deploys

From the Mac's main checkout, on a clean, up-to-date `main`, and **only with the user's
approval for that deploy**: `cargo xtask deploy --dry-run`, then `cargo xtask deploy`. It
replaces binaries and migrates, never units. A change to a unit needs
`sudo bash deploy/install-pc.sh --skip-runners` on the PC, which the user types
([machines.md](references/machines.md#deploys)).

## Known traps

| Symptom | Cause and fix |
| --- | --- |
| A test's stand-in script fails with `ETXTBSY`, "text file busy" (Linux, CI) | A thread spawning a child copied the file's write descriptor. Write scripts with `muster_testkit::script::write_executable`, never `std::fs::write` + chmod (#161) |
| Merge refused: "N of 5 required status checks are expected" | The required checks' run is missing or superseded on the head. `gh pr update-branch <n>` starts a fresh `pull_request` run; the new head then needs a re-audit (#158, #160) |
| `starts_answers_a_query_and_is_gone_after_drop` fails on the Mac | `/proc` read in the test (#93), fixed on `main` in #137: merge `origin/main` into an older branch |
| clippy `too_many_lines` on a long test | Split the test, or `#[expect(clippy::too_many_lines, reason = "...")]`, never `#[allow]` ([rule 2](../../../docs/development/rust-style.md#structure)) |
| `openapi` fails after a `/v1` change | Regenerate with `cargo xtask openapi`. A break that is meant carries `breaking` until Gate 3, and `openapi` is rerun by hand after the label changes ([recipe](../../../docs/development/pull-requests.md#ci)) |
| A server test is skipped locally | No SurrealDB found. Set `MUSTER_SURREAL_BIN` to a 4.0.1 binary; `MUSTER_REQUIRE_SURREAL=1` makes a skip a failure, as in CI ([Testing](../../../docs/testing.md#fault-injection)) |
| The Mac crawls during builds | Too many builds at once (18 GiB). Wrap every build in `mac-cargo-lock` (two shared slots) |
| A worktree's disk fills | A Muster `target/` reaches 90–100 GB; the orchestrator deletes a finished worktree's `target/` once its branch is merged |
