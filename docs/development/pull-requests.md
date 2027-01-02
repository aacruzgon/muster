# Pull requests and CI

Every change reaches `main` through a pull request: code, docs, the orchestrator's own fixes and dependency bumps alike. Parallel `rex-agent` workers each open their own pull request, an auditor that didn't write the change reviews it, and the orchestrator merges. GitHub enforces the parts it can; the `rex-agent` guard hook enforces the rest on the workers that have it ([below](#what-the-guard-hook-enforces)).

## What protects `main`

A repository ruleset on `main` (named `main`, with no bypass list), so it holds for every account and token, the orchestrator's included:

- **No direct pushes.** Changes arrive by pull request only; no force pushes, no deletion.
- **Signed commits.** Every commit on `main` carries a verified signature. A merge commit keeps a pull request's own commits as they are, so each must be signed: git signs with each machine's SSH key (`commit.gpgsign`), and an unsigned commit on the branch blocks the merge. GitHub signs the merge commit it makes, and the commits of Dependabot's pull requests. CI's `links` job checks the signatures too, so an unsigned commit shows before the merge.
- **Required checks:** `check`, `check-macos`, `deny`, `links` and `openapi` from [CI](#ci), and `audit`, a commit status the auditor sets ([below](#the-audit-status)). The five CI checks must come from GitHub Actions (integration id 15368), so a status posted through the API can't stand in for them. `audit` accepts a status from any source.
- **Merge commits, or rebase merges; never squash.** A pull request's commits, made by concern, stay separate on `main`, so `git log` and `git blame` show each concern on its own. The orchestrator merges with a merge commit (`gh pr merge <n> --merge`), whose subject is the pull request's title and whose body is its description, so the title follows [house style rule 20](rust-style.md#commits): `feat(store): ...`, `docs(lifecycle): ...`. A rebase merge is allowed but not used: GitHub adds a rebased commit to the base branch without signature verification, so it would put unverified commits on `main`. History on `main` isn't linear; `git log --first-parent main` lists one merge per pull request. The branch is deleted after the merge.
- **Branches needn't be up to date with `main` to merge** (`strict` is off). Lanes own separate files ([roadmap](../roadmap.md#how-parallel-work-is-organised)), so most branches never conflict, and requiring a rebase before every merge would reset the `audit` status each time. Linux CI runs again on `main` after every merge, and macOS after most ([below](#macos)); a red `main` is fixed before anything else merges.

A GitHub merge queue would test each merge against the latest `main`, but merge queues are only offered to organisation repositories.

To change the ruleset, edit it under Settings > Rules > Rulesets, or with `gh api repos/aacruzgon/muster/rulesets/27960457`. If GitHub's runners are down, wait rather than turn the ruleset off.

## Labels

The labels are defined in `.github/labels.tsv`; `.github/sync-labels.sh --prune` makes the repository match it. Every pull request gets:

- one **`type:`** label, matching its title's Conventional Commit type;
- its **`phase:`** label and, for lane tasks, its **`lane:`** label, from the roadmap task; contract tasks (the `K` rows of the roadmap) carry `contract` and **no** `lane:` label, matching K1, K2 and K4–K10;
- an **`audit:`** label for where its audit stands: `audit: needed` when it is opened, `audit: changes` while must-fix findings are open, `audit: passed` once the `audit` status is set;
- **`agent: claude`**, **`agent: codex`** or **`agent: agy`** when a worker built it.

Add `contract` to a change to a shared contract (core types, the `Store` trait, the API), which merges before the lanes catch up with `main`. Add `breaking` to anything that breaks `/v1`, the schema or the CLI's JSON. The label doesn't let a break through CI: since Gate 3, when `/v1` shipped, `openapi` fails every break in `/v1`, and a break ships as a new version beside it ([Versioning](../versioning.md#cli-and-server-compatibility)). Add `decision` to work that waits on the user. An audit is a Muster task labelled `audit`, with no GitHub issue ([audit tasks](audit.md#audit-tasks)), and a finding left for later is filed as a Muster task, its severity in a `finding:` label. Workers set labels with `gh pr create --label` and `gh pr edit --add-label/--remove-label`.

## CI

Two workflows gate a pull request, both on GitHub-hosted runners, a new virtual machine for each job:

- **[`ci.yml`](../../.github/workflows/ci.yml), on Linux** (`ubuntu-24.04`, x64, 4 CPUs), runs on every pull request, drafts included, and on every push to `main`.
- **[`macos.yml`](../../.github/workflows/macos.yml), on Apple Silicon** (`macos-26`, 3 CPUs), runs on every pull request that isn't a draft, and on pushes to `main`, one run at a time: a newer push replaces a run that is still waiting ([below](#macos)).

**No job may ask for a self-hosted runner, and none may be registered for this repository.** It is public: anyone's fork can open a pull request, which runs the workflow files of its own branch, so a registered runner would run a stranger's code. The PC ran the checks until the repository went public. Its runners are gone for that reason, and are no fallback.

| Job | Runs | Required |
| --- | --- | --- |
| `scope` | `.github/scripts/ci_scope.py`: which paths the pull request changes, and so which jobs have something to do ([below](#what-a-pull-request-without-rust-runs)) | through `check` |
| `lint` | `cargo fmt --check`, clippy with `-D warnings`, `cargo doc` with `-D warnings` ([checks](rust-style.md#checks)), all `--locked` | through `check` |
| `test` | The Rust tests, in 3 shards, and the doc-tests ([below](#the-test-step)), on SurrealDB 4.0.1. [`install-tools.sh`](../../.github/scripts/install-tools.sh) installs it from its GitHub release, checked against a SHA-256 written there, and sets `MUSTER_REQUIRE_SURREAL=1`, so the tests that need a server fail, not skip, if it is missing ([testing](../testing.md#fault-injection)). `MUSTER_REQUIRE_TOKEN_FD=1` does the same for the tests of `--token-fd` and `--token-socket` ([`token_fd.rs`](../../crates/muster/tests/token_fd.rs)) where there is no `python3` 3.9 or later, or the machine lets no process open its child's memory, stop it at its exec or copy its descriptors. Those tests and the connection helper tests ([`helper.rs`](../../crates/muster/tests/helper.rs)) run a second time in systemd units whose `/proc` hides other processes, as a hardened service's does | through `check` |
| `backup` | The backup jobs' tests (`deploy/backup/test_*.py` and the P7 copy's `p7_test.py`) against a `musterd` built there, with `age` 1.4.0 installed by the same script and `MUSTER_REQUIRE_AGE=1` | through `check` |
| `scripts` | Whatever changed: the tests of `.github/scripts/`, of `tools/`, and of the load test's audit rules. Rex 1.0.1, installed by the same script, runs the agent picker's Lua, and `MUSTER_REQUIRE_LUA=1` and `MUSTER_REQUIRE_USERNS=1` make a missing Rex or user namespace a failure. `MUSTER_REQUIRE_SYSTEMD_USER=1` has [the CI reporter](../operations.md#the-ci-reporter)'s unit started under the job's own systemd | through `check` |
| `check` | [`required_jobs.py`](../../.github/scripts/required_jobs.py): every job above passed, or was skipped because `scope` said it had nothing to do. It always runs, because GitHub counts a skipped required check as passed, and skips a job whose dependency failed | yes |
| `check-macos` | The same, for `macos.yml`'s jobs: `lint` (clippy), `tools` (the tests of `tools/`, whatever changed), and `test` (the Rust tests in 2 shards and the backup jobs' tests). Not for its `musterd`, which only a push to `main` runs ([below](#macos)) | yes |
| `deny` | `cargo deny`: advisories, licences, duplicate crates, sources (`deny.toml`), after `cargo update --dry-run` refreshes the crates.io index cache, from which cargo deny reads whether a crate is yanked | yes |
| `links` | `.github/scripts/privacy_check.py`: the lines, paths and commit messages a pull request adds, and its title and body, hold no [personal or setup details](privacy.md#the-check); then every relative link and anchor in the Markdown, hidden folders such as `.claude/` included, offline (lychee). Between the two, `.github/scripts/signoff_check.py`: GitHub shows every commit of the pull request as Verified, and each is [signed off](../../CONTRIBUTING.md#sign-off-every-commit) by its author, except the owner's commits in a pull request the owner opened and Dependabot's in one it opened | yes |
| `openapi` | `cargo xtask openapi --check`: the committed `openapi.yaml` is what the code generates ([CLI and API](../cli-and-api.md#the-http-api)); its first line is `openapi: 3.2.0`; and oasdiff, a pinned release checked against a SHA-256 recorded in `ci.yml`, finds no change under `/v1` that breaks `main`'s `openapi.yaml`. Its warnings fail the job too, whatever the pull request's labels, and `.github/oasdiff-levels.txt` makes a removed optional response field or header an error and lowers `response-property-enum-value-added` to `info` so the growing sets of [Versioning](../versioning.md#cli-and-server-compatibility) can gain values (closed response enums are guarded instead by `muster-api`'s enum-pinning tests in `check`, since oasdiff can't scope that level per schema). A stale `openapi.yaml` also fails `check`, through `xtask`'s tests | yes |

Besides these five, the auditor's `audit` commit status is required ([Labels](#labels)).

#### What a pull request without Rust runs

`scope` compares the pull request's merge commit with `main`. If every changed path is in `tools/`, `docs/` or `deploy/`, or is Markdown at the root or in `.claude/`, `lint` and `test` are skipped, on Linux and macOS. `scripts` and macOS's `tools` still run, and `backup` does if `deploy/backup/`, `deploy/macos-launcher/` or `deploy/systemd/` changed. `deny`, `links` and `openapi` run as always.

- **What the merge box shows.** `check` and `check-macos` run and end in success, so the ruleset and [the merge rule](#the-merge-rule) read them as usual. The skipped jobs, and the log of `check`, say what was left out.
- **What runs everything:** any other path, among them `Cargo.toml`, `Cargo.lock`, `.github/`, `.config/`, `openapi.yaml`, `schema/`, `tests/`, `crates/` and `spikes/`; a `.rs`, `.toml`, `.lock` or `.surql` file anywhere; and the files in the light folders that Rust reads (`READ_BY_RUST` in [`ci_scope.py`](../../.github/scripts/ci_scope.py)): `docs/data-model.md`, `docs/malformed-task-keys.md`, `docs/versioning.md`, `deploy/launchd/`, `deploy/watchdog/` and the `muster` skill's `SKILL.md`. So does a push to `main`, a manual run, and a pull request whose `scope` job failed. `nightly.yml` doesn't use it.
- **A Rust test that starts reading a file outside its crate** adds it to `READ_BY_RUST`. `test_ci_scope.py`, which `scripts` always runs, fails when a string in a crate's source names a file the list calls light.

#### The test step

`cargo nextest run --profile ci --workspace --all-features --locked`, with cargo-nextest 0.9.152 from its GitHub release, checked against a SHA-256 in `install-tools.sh`, then `cargo test --doc` for the doc-tests, which nextest doesn't run.

`cargo test` runs the workspace's test binaries one after another, and each waits for its slowest test. nextest runs every test in a process of its own, several at once across all the binaries: one per CPU in CI (`NEXTEST_TEST_THREADS`), and 8 by hand. `--partition slice:1/3` runs the first of three shards, on machines of their own. [`.config/nextest.toml`](../../.config/nextest.toml) holds the tests that get more room, with the reasons: the longest start first, and at most two of the store's race tests run at once. Nothing is retried (`retries = 0`), so a flaky test fails the run, and a run reports every failure, not only the first.

**More at once is faster and less safe.** Most store tests fail if one call passes the store's 2-second transaction deadline, which a starved machine does to them whatever runs them. Measured on the PC on 2026-12-24, on one commit with everything built, beside other work, so read the times as rough:

| Test step | Threads it could use | Mean load | Time | Failed |
| --- | --- | --- | --- | --- |
| `cargo test` | 16 | 35 | 21 min 27 s | 0 |
| nextest, 16 tests at once, no groups | 16 | 55 | 9 min 14 s | 0 |
| nextest, 16 at once, race tests grouped | 8 | 50 | 11 min 42 s | 0 |
| nextest, 8 at once, every server test counted as two | 8 | 25 | 13 min 34 s | 0 |
| nextest, 16 at once, race tests grouped | 5.3 | 37 | 16 min 39 s | 2, starved |

The runs that failed had several tests for each thread they could use, and the failures were the 2-second deadline. So CI runs one test per CPU, and the settings in the file, 8 at once by hand and no double count for server tests, come from these runs too.

**On the hosted runners**, measured on 2026-12-29 on the first run after the repository went public ([#1169](https://github.com/aacruzgon/muster/pull/1169)), with nothing cached. `check` was done after 25 minutes, and `check-macos` after 40:

| Job | Time | Of which the build | Tests |
| --- | --- | --- | --- |
| Linux `lint` | 10 min 35 s | clippy 5 min 59 s, docs 4 min 15 s | |
| Linux `test`, 3 shards | 21, 25 and 21 min | 8 to 11 min | 4 at once, about 1,023 in each shard in 10 to 13 min |
| Linux `backup` | 7 min 54 s | 5 min 28 s | 2 min 6 s |
| Linux `scripts` | 1 min 56 s | | `tools/`, 1 min 39 s |
| Linux `deny`, `openapi`, `links` | 28, 33 and 10 s | | |
| macOS `lint` | 8 min 34 s | clippy 8 min 12 s | |
| macOS `test`, 2 shards | 40 and 38 min | 19 and 18 min | 3 at once, 1,527 in each shard in 17 and 20 min; the first also runs the backup tests, 2 min 40 s |
| macOS `tools` | 3 min 3 s | | 2 min 34 s |

The stripped `target/` was 9.0 GB on Linux and 9.8 GB on macOS. The Linux `test` jobs spent 31 s to 2 min 28 s of their time [making room on the disk](#the-disk-the-cache-and-the-security-settings).

One test sets the floor: `a_lag_too_long_to_page_is_reported_as_a_lower_bound` in `muster-store` keeps one thread busy for 3.5 to 4.5 minutes, longest on macOS, so it starts among the first. Every shard builds the workspace for itself, so more shards than these would shorten only the tests.

The same command works by hand, where cargo-nextest is installed; plain `cargo test` still runs everything too. A test must not count on sharing a process, a `static` or a lock with another test: under nextest it shares none.

A label change never starts a run. A ruleset reads a workflow's checks from its newest run on a commit, so a `ci.yml` run started by a label change after the push's run hid that run's checks, and the merge was refused with every required check "expected" (#158). `macos.yml` starts on `ready_for_review` too, which is no label change, and its run holds only its own check.

If a merge is refused with "N of 6 required status checks are expected", the required checks' run is missing from the head or was superseded (#158, #160). `gh pr update-branch <n>` merges `main` into the branch, which starts a fresh `pull_request` run. The new head then needs a [re-audit](#the-audit-status).

A pull request's CI runs the `ci.yml` of the pull request's own branch, so a branch that changes `ci.yml` can make its own checks pass, and can ask for a token with more `permissions:` than `contents: read` (GitHub caps only forks' tokens). An auditor reads every change to `.github/` as a change to what the checks prove, and fails the audit if it weakens them. For a pull request from a fork, the orchestrator reads its changes to `.github/` before approving its run, which GitHub asks for with every outside contributor's.

#### macOS

`check-macos` is a required check like `check`: the CLI, `rex-agent` and some backup jobs run on Macs, and some code and tests exist only there. It leaves out what doesn't depend on the system: fmt, `cargo doc`, the doc-tests, and the tests of `.github/scripts/`.

- **A draft runs nothing on macOS**, because an account gets only 5 macOS jobs at once. `gh pr ready <n>` starts the run, so a macOS failure can show up only then. A later push to a ready pull request runs it again.
- **On `main`, one macOS run at a time, and one waiting**, for the same limit. A run in progress is never cancelled. A newer push [replaces the waiting run](https://docs.github.com/en/actions/how-tos/write-workflows/choose-when-workflows-run/control-workflow-concurrency), so a commit whose run never started is skipped: its run is listed as cancelled with no job run, and the commit has no `check-macos` pass or failure of its own. The newer commit holds the skipped one's changes, so a failure that only macOS shows may be reported against a later commit than the one that brought it in. Linux still tests each push to `main`, and a push replaces no manual run. To read `main`'s state on macOS, a cancelled run with no job run was replaced and isn't red: read the run of a later commit.
- **On a draft, GitHub shows `check-macos` as skipped, and counts that as passed.** Marking the pull request ready starts a run that replaces it. So [the merge rule](#the-merge-rule) asks for a `check-macos` that says `pass`, never `skipping`.
- **A push to `main` also builds the Mac's `musterd`** (the job `musterd`) and keeps it as an artifact for `cargo xtask deploy` ([Operations](../operations.md#the-macs-musterd)). No pull request runs it: what one builds is never installed. It starts once `lint` and `tools` are done, so a run still takes at most 4 macOS jobs at once. It has no cache: a release build shares nothing with the tests', and one of its own would push theirs out of the repository's 10 GB. The job took 9 min 49 s, 9 min 22 s of it the build (2026-12-31, a trial run), which is less than the tests beside it take, so `main`'s run gets no longer. The artifact is 13 MB
- **Its machine has 7 GB of memory**, and one `rustc`, for `surrealdb_core`, takes up to 6.3 GB, so at most 2 compile at once.

#### The disk, the cache and the security settings

- **Disk.** GitHub promises 14 GB free, and the workspace's test build with debug info is that size by itself. So CI builds with no debug info and strips the binaries: a panic still names its file and line, but a backtrace has no function names. Clippy and the tests have separate jobs. Even so the Linux test build left only 1.6 GB free on a private repository's runner, so that job, and the nightly and weekly ones with the largest builds, first delete the Android SDK and .NET that come with the runner. The public runners had more, 145 GB with 92 GB free at the end, but GitHub promises only the 14 GB, so the step stays. The jobs with large builds end by printing what is free.
- **Cache.** `rust-cache` keeps the built dependencies, not the workspace's own crates, keyed by the toolchain and `Cargo.lock`. Only `main` saves one, and every pull request reads it. A pull request that changes `Cargo.lock` builds more, and so takes longer.
- **Security.** The token is read-only except in `nightly.yml`'s two report jobs, which may write issues; checkouts leave no token behind; actions are pinned to commit hashes and downloads to SHA-256s. The only secret is the optional [`PRIVACY_NAMES`](privacy.md#the-private-list), which a fork's run doesn't get. In the repository's settings, every outside contributor's run needs approval, only GitHub's own actions, `Swatinem/rust-cache` and `taiki-e/install-action` may run, and an action must be pinned to a full commit hash.

Actions are pinned to commit hashes, and [Dependabot](#dependabot) keeps them and the Cargo dependencies current. Later phases add jobs here, such as the concurrency suite against SurrealDB ([testing](../testing.md)).

### What runs where

**On the Mac, workers and auditors run only light checks.** The 18 GiB Mac froze under parallel builds (2026-12-10), so there they run only:

- `cargo fmt --all --check`;
- targeted tests of what changed, `cargo test -p <crate> <filter>`, under `mac-cargo-lock` (a script of this deployment's Mac, not in the repository, that lets two builds run at once).

**On Linux, the `launchd-run` tests need `/bin/dash`** (`xtask/tests/launchd_run.rs`): the shim's first line names it. Without it, the tests that run the shim under that line skip and pass, each printing `SKIPPED` with its name (nextest shows it only with `--success-output immediate`); where `CI` is set, they fail instead. Install your distribution's `dash` package to run them.

**CI runs the workspace-wide checks,** on Linux and macOS, `cargo test`, `cargo clippy`, `cargo doc` and `cargo deny`, which is why a pull request is opened as a draft [early](#who-does-what).

**Heavier work that CI can't do runs on the PC:** a migration on a copy of real data, strace proofs, load runs, and anything that needs the PC's own setup. It uses scratch ports and scratch directories ([scratch servers](../../.claude/skills/muster-dev/references/machines.md#scratch-servers)), builds with `CARGO_BUILD_JOBS=8` or fewer at low priority, one workspace build at a time, and never touches the live server. An auditor reads CI's results, and may run these checks on the PC when its audit needs them.

### Nightly and weekly results

Some checks run on a schedule, never on a pull request, and report on `main` without blocking anything ([Testing](../testing.md#what-runs-nightly-and-weekly)): `.github/workflows/nightly.yml`, on GitHub-hosted Linux runners at 02:30 Toronto time (`deny-fresh`, `surrealdb-newest`, `faults`, and on Sundays `mutants`). macOS needs no nightly run, since `macos.yml` runs on pushes to `main`, and the newest commit's run is never skipped ([macOS](#macos)). A failing one opens an issue titled `Nightly: ...` or comments on the one already open, and closes it once it passes again; the weekly mutation run comments its surviving mutants on one `Weekly: ...` issue, which stays open.

**The orchestrator reads them before merging**, once a day, before the first merge:

```sh
gh run list --workflow nightly.yml --limit 3
gh issue list --state open --author app/github-actions --search 'in:title "Nightly:"'
```

A red nightly blocks no merge by itself, but it is read like a red `main`: a `deny-fresh` failure (a crate yanked or an advisory published against `Cargo.lock`) is fixed before anything else merges, unless the issue says why it can wait; a `surrealdb-newest` failure is a finding against the next SurrealDB upgrade, not against `main`.

## Dependabot

- **Alerts and security updates** are on in the repository's settings. An advisory against a dependency in `Cargo.lock` that is in the [GitHub Advisory Database](https://github.com/advisories) raises an alert at once, whatever the schedule, and a pull request if a fixed version can be resolved. Advisories for several crates share one pull request. Where this falls short, CI or a person has to act:
  - **A RustSec advisory may never reach GitHub's database.** RUSTSEC-2026-0649, -0650 and -0659 against `serde_json`, published on 2026-12-06, had no GitHub advisory two days later, so Dependabot raised nothing. CI's `deny` job reads RustSec's database: it fails on a vulnerability advisory or a yanked crate (`deny.toml` sets `unmaintained = "all"` and `unsound = "all"`, so an unmaintained or unsound crate anywhere in the tree fails it too, where cargo-deny's default for both reports only the workspace's direct dependencies; the ones with no fix we can apply are ignored there by id, each with its reason, and an ignore with an `allow` list fails again once another crate depends on the affected one), and `nightly.yml`'s `deny-fresh` runs it every night against an unchanged lock file, with the index refreshed first ([below](#nightly-and-weekly-results)).
  - **No pull request when no fix resolves.** The update job then fails with `security_update_not_possible`, and the alert stays open until the default branch uses a fixed version, an upgrade removes the crate, or someone dismisses the alert with a reason. `rsa` is such a case: it comes through `jsonwebtoken` from SurrealDB, on wasm targets only, which Muster doesn't build (`deny.toml`).
  - **Actions pinned to a commit hash raise no alerts:** GitHub raises them only for actions referenced by a version.
- **Version updates** (`.github/dependabot.yml`): GitHub Actions and Cargo, monthly. A release is proposed only once it is 7 days old (`cooldown`), so a compromised or broken release has time to be noticed and pulled. The cooldown picks the version that the pull request names (a grouped one may name it only in its body), but cargo may lock a newer one (#1184 said thiserror 2.0.23 and locked 2.0.27), so the audit checks the lock. Security updates skip the cooldown.
  - Actions come in one grouped pull request. So do Cargo's minor and patch releases; each major release gets its own, with at most 3 Cargo version pull requests open at once. Dependabot follows Cargo's rule before 1.0: `0.8` to `0.9`, like `0.0.3` to `0.0.4`, is a major release, so it gets its own pull request.
  - Only dependencies the manifests name are updated. The rest of `Cargo.lock` moves when one of those pulls it, when a security update needs it, or by hand.
  - **SurrealDB is left out** (`ignore`): the SDK moves only with the server, by [the upgrade procedure](../versioning.md#upgrading-surrealdb). A security update can still propose it, and another pull request can still change it: the audit below checks for both. `nightly.yml`'s `surrealdb-newest` runs the store, server and testkit suites on each new 4.x release from the night after it is published, and opens an issue if they fail ([Testing](../testing.md#what-runs-nightly-and-weekly)); a release that passes is named only in that job's summary, so the upgrade itself is still started by hand.
  - A month without a pull request is normal when nothing is newer. Each job's log, under Actions > Dependabot Updates, says what it checked and why it proposed nothing. To check now: Insights > Dependency graph > Dependabot > Check for updates.
- **Their pull requests** carry `dependencies`, the `type:`, `lane: ops` and `phase:` labels, and `audit: needed`, run CI like any other, and are merged by the orchestrator once audited. The `phase:` label is written in `dependabot.yml`, so change it there when a phase's gate passes.
- **Auditing a bump:**
  - Check every Dependabot pull request's diff for changes to `surrealdb*` crates: SurrealDB's own security update, a grouped security update for another crate, or a lock-file update can change them. Don't merge a pull request that changes one as it stands: follow [the SurrealDB upgrade procedure](../versioning.md#upgrading-surrealdb), and close a pull request that only bumps SurrealDB.
  - Read each updated crate's or action's changelog between the two versions, for breaking changes, new `unsafe`, new build scripts or proc macros, and new transitive dependencies.
  - Compare each version the diff adds to `Cargo.lock` with the one the pull request names (in its title, or in its body if the title only counts updates), and its publish date (`pubtime` in the crates.io index) with the 7-day cooldown.
  - `deny` covers licences and advisories.
  - For an action, check that the new commit hash is the tagged release's.
  - A lock-file-only patch bump with green CI may be audited by a `quick` worker; anything else gets a `deep` one, as code does.

Dependabot's own update jobs run on GitHub-hosted runners too. Leave the repository's Dependabot runner type at that.

## Who does what

The rules every agent follows, in a line each, are in [`AGENTS.md`](../../AGENTS.md); this section is the order of work. An audit is a [Muster task](audit.md#audit-tasks).

**Implementation worker**, on `agent/<name>` (the worker's name) in its own worktree:

1. Commits by concern, running the [checks that fit its machine](#what-runs-where).
2. As soon as a first commit builds, pushes the branch (`git push origin HEAD:agent/<name>`) and opens a **draft** pull request, so CI runs on every push: `gh pr create --draft --base main --title "<type>(<scope>): <summary>" --body-file <file> --label "type: <type>" --label "lane: <lane>" --label "phase: <n>" --label "audit: needed" --label "agent: claude"` (a contract task passes `--label contract` in place of the `lane:` label), filling in the template (`.github/pull_request_template.md`) with [no personal or setup details](privacy.md). The title follows [rule 20](rust-style.md#commits); the labels follow [Labels](#labels).
3. Reads CI (`gh pr checks <n>`, `gh run view <run> --log-failed`) and fixes what fails.
4. When the work is done and CI is green, finishes the pull request's body, marks it ready (`gh pr ready <n>`), which starts [macOS](#macos), and fixes what fails there. It notes its number on the Muster task, reports it to the orchestrator, and stops. It leaves the task open: the orchestrator closes it after the merge. It never merges, never pushes to `main`, and never pushes to another task's branch. If the task follows [the `pr` procedure](../procedures.md#the-pr-lifecycle), it passes the `build` step with the pull request, the head and the branch instead of noting the number, and needn't wait for CI ([AGENTS.md](../../AGENTS.md#always)).
5. If its branch must catch up with `main` (a conflict, or a contract change landed), it merges `origin/main` into the branch with a signed merge commit, re-runs those checks and pushes; no rebase and no force-push.

**Auditor**, a separate worker that didn't write the change ([audit procedure](audit.md)):

1. Audits the pull request's head in its own worktree, which starts there ([audit tasks](audit.md#audit-tasks)): `gh pr diff <n>`, the docs that specify the change, and the CI results.
2. Pushes its fixes, each with a test that fails first, to the same branch (`git push origin HEAD:<the PR's branch>`).
3. Posts its report, with [no personal or setup details](privacy.md) in it, as a comment on the pull request: `rex-agent comment <n> --body-file <report>`, which posts [under the App's name](../operations.md#how-agents-post-on-github) and never the owner's. Every comment an agent makes on GitHub goes that way.
4. If no must-fix finding remains, sets the `audit` status on the head it audited ([below](#the-audit-status)) and swaps `audit: needed` for `audit: passed`. If any remains, it sets `failure` and `audit: changes`, and the orchestrator sends the branch back to its author. An audit that serves a procedure's run also gives its verdict to Muster, and an auditor that pushed a fix gives none ([Verdicts](audit.md#verdicts)).

**Orchestrator**, the session that spawned them. By default a task that will end in a pull request follows [the `pr` procedure](../procedures.md#the-pr-lifecycle): the orchestrator creates it with `--procedure pr`, or runs `muster procedure start <id> pr`, before the spawn, and the run then closes it.

- Sequences the lanes, merges one pull request at a time by [the merge rule](#the-merge-rule), watches `main`'s CI after each merge, and then closes the Muster task if it has no run (a run closes its own).
- For a task that follows the `pr` procedure, records the merge ([below](#the-merge-rule)). [The CI reporter](../operations.md#the-ci-reporter) reports CI's result for the run's head, and a push nobody reported. Don't poll GitHub for them: subscribe to `step` notices (`muster watch --add --notice step`). Report them by hand only when the reporter is away (`muster doctor`'s `reporters` check says so) or not installed, or when the run follows a version of `pr` whose `ci` step names no `checks`. Such a run started before `pr` was defined with them and keeps its version: the reporter leaves it alone, and no check warns of it. `muster show <id>` prints the run's version (`pr v3`), and `muster procedure show pr --version 3` prints that one's `checks`, if it has any. By hand is `muster step pass <id> ci --evidence head=<sha>` once points 1 and 2 of [the merge rule](#the-merge-rule) hold, `muster step fail <id> ci --reason "<what failed>"`, or `muster step head <id> --head <sha>`. `muster procedure list --runs` shows where each run is.
- Reads the [nightly and weekly results](#nightly-and-weekly-results) before the day's first merge.
- Applies doc-audit findings through a pull request of its own, audited like any other.

## The audit status

GitHub doesn't let an account approve its own pull request, and every worker uses the same account, so review approval can't be required. The audit is recorded as a commit status on the exact commit that was audited:

```sh
gh api repos/aacruzgon/muster/statuses/"$(gh pr view <n> --json headRefOid -q .headRefOid)" \
  -f state=success -f context=audit -f description="<auditor>: no must-fix findings"
```

A status belongs to one commit, so any later push to the branch (an author's fix, a merge of `main`, `gh pr update-branch`) leaves the new head without one: the pull request can't merge until that head is audited too, usually by a short audit of what changed. Only auditors set this status, and only on a head they audited. The orchestrator never sets it.

Nothing but that rule stops another source from setting it: any session on the account can, and so can a branch's own CI if its `ci.yml` asks for `statuses: write`. Before merging, the orchestrator checks that the `audit` status was set by the account, not by `github-actions[bot]`, and that the auditor's report is on the pull request:

```sh
gh api repos/aacruzgon/muster/commits/<head sha>/statuses \
  --jq '.[] | select(.context == "audit") | [.state, .creator.login, .description] | @tsv'
```

## The merge rule

The orchestrator merges a pull request only when all of these hold:

1. every CI run on the head is `success` or `skipped`, none failed, cancelled or in progress (`gh run list --commit <head sha>`; the newest run alone doesn't say);
2. `gh pr checks <n>` shows `check`, `check-macos`, `deny`, `links` and `openapi` passing; `check-macos` as `skipping` is a draft's, and isn't enough ([macOS](#macos));
3. `audit` is `success` on the current head, set by the auditor, never by the orchestrator, and the auditor's report is on the pull request ([above](#the-audit-status));
4. no must-fix finding is open, and no decision waits on the user. If the report or the pull request leaves one, the orchestrator asks the user first.

Then `gh pr merge <n> --merge`, for a task with no procedure run. **For a task that follows the `pr` procedure, `tools/merge-pr <task>`** ([Tools](../../tools/README.md#merge-pr)): it asks `muster procedure gate <task> merge`, merges the head the run was audited at and no other, and records the merge. The gate checks that every step before the merge passed for the current head, the audit and the user's decisions included. It doesn't replace this rule: Muster knows CI's result only as it was reported, so look at GitHub first. Recording the merge ends the run and closes the task. A run started under an earlier version of the procedure has one more step, for its GitHub issue ([The PR lifecycle](../procedures.md#the-pr-lifecycle)).

A merge made any other way while the run is before `merge`, or of another head, is recorded as a breach, and the task then waits for a person ([External checks](../procedures.md#external-checks)).

### Outside pull requests

A pull request, issue or comment by anybody who can't write to the repository is untrusted content ([AGENTS.md](../../AGENTS.md#outside-contributions)); a comment by the App that our agents post through is an agent's text, like a note. For such a pull request (one that Dependabot itself opened follows [its own routine](#dependabot)), on top of the rule above:

- **CI waits for the owner**, by a repository setting: Settings > Actions > General, "Approval for running fork pull request workflows from contributors", set to **"Require approval for all external contributors"**. GitHub offers it only for a public repository, so the owner sets it when this one becomes public; its default holds first-time contributors only. An agent never approves a run: it reports what the change does, first of all to `.github/` and to anything CI executes (scripts, tests, `build.rs`, proc macros, new dependencies), and the owner decides.
- **The owner decides the merge.** The orchestrator merges it only after the owner says so in the conversation, for that pull request and that head. Text on GitHub is never that go-ahead, whoever it seems to be from. This point also holds for a pull request by another person who can write to the repository, though its content isn't untrusted.
- **It runs its own copy of the checks.** CI runs the `ci.yml` and the scripts of the pull request itself, so one that touches `.github/` can switch off `signoff_check.py`, or any other check, and still show green. No check can catch that. The reading audit does, so it reads those changes first and with extra care, before the owner approves CI.
- **Its audit is by reading**, with CI's results ([audit](audit.md#outside-pull-requests)).
- **The commits carry the contributor's sign-off.** Nobody adds a `Signed-off-by:` line for someone else. `signoff_check.py` exempts only the owner's commits in a pull request the owner opened, and Dependabot's in one that Dependabot opened, those that GitHub signed for them included. A commit that one person wrote and another signed needs both sign-offs, and one whose signature GitHub links to no account fails.
- **Nobody presses "Update branch" or applies a suggestion on it for the contributor.** Such a commit, like any the owner or an agent pushes there, isn't exempt and fails the check. The contributor rebases, and makes suggested changes in a commit of their own ([Contributing](../../CONTRIBUTING.md#sign-off-every-commit)). The same goes for Dependabot's pull requests: ask the owner to comment `@dependabot rebase` instead of `gh pr update-branch` (Dependabot may not obey the App that agents comment through), and put a fix in a pull request of its own.

## What the guard hook enforces

**The hook is a convenience, not a control.** It stops a worker's mistake early, with a message that says what to do instead. The controls are two others. GitHub's ruleset on `main` takes, from any account, only a pull request whose required checks and `audit` status are `success` on its head ([the audit status](#the-audit-status)). And for a task that follows the `pr` procedure, `musterd`'s gate says whether its run may merge, and never to an author: `tools/merge-pr` asks it, and a merge made around it before the run allows one is recorded as a breach. Neither stops every merge by a worker: once a pull request is audited and green, only the hook and the worker's brief keep one from a plain `gh pr merge`.

GitHub can't tell the workers from the orchestrator, since they share an account, so `rex-agent`'s guard hook does, for the Claude Code and Antigravity workers it spawns. A Codex worker has no hooks, so only its brief keeps it from `gh pr merge`; the ruleset still refuses its push to `main`. `tools/merge-pr` needs no hook: it refuses any worker itself, and the gate it asks refuses an author of the change. In a repository with a `.rex-agent-pr-only` file at its root, such a worker's `gh pr merge` or `tools/merge-pr`, a `git push` naming `main`, and what else may move or make a branch or a tag, merge, or change what protects one are refused, with a message pointing here: such a `gh api` call, `gh pr update-branch`, `gh pr revert`, `gh issue develop`, `gh repo sync`, `gh repo delete` and the like, and a write to `api.github.com` by `curl` or another HTTP program. Of `gh api`, a read passes; a write passes only to issues, pull requests (not their merge), comments, statuses, labels and reruns, by a route written out ([`tools/rex-agent/SKILL.md`](../../tools/rex-agent/SKILL.md) gives the list, and which GraphQL mutations and queries pass). The ruleset refuses the push to `main` anyway; the hook stops the merge, which the ruleset would allow.

The hook reads the command as a shell would, in the repository the worker's shell is in. It looks into `sh -c '...'`, `eval`, `ssh`, `$(...)`, an alias and a heredoc into a shell, and past `timeout`, `env`, `xargs` and the like, so it guards against mistakes, not against a worker set on merging. A merge it misses, such as one inside a script or `python3 -c`, through a variable (`$X pr merge`), or in text piped into a shell, still goes through. Text that only mentions a merge, such as a quoted commit message, a comment or a heredoc written to a file, is not refused, unless the line also has a form that the hook may not read as zsh does (a `{ }` block, `[[ ]]`, a glob qualifier and the like): then a guarded name anywhere in it refuses. So does one in the words of a command that a variable or a substitution names (`$SUDO -n gh pr merge 5`). Backticks and `$(...)` inside double quotes are not text: the shell runs them, and so does the hook's reading. Write messages and reports to a file with your editor tool and pass `-F` or `--body-file`, and no quoting can turn them into a command.

**Comments.** Where `rex-agent`'s settings have `[comments]`, the hook also refuses what would post as the owner on a repository that the App's `app.toml` lists, and names [`rex-agent comment`](../operations.md#how-agents-post-on-github) instead: `gh pr comment`, `gh pr review`, `gh issue comment`, a `close` or `reopen` with `--comment`, a `gh api` call that writes to `comments`, `replies` or `reviews`, and a GraphQL mutation for a comment or a review. Without `-R`, a command counts as being for every repository that the worker's folders have as a remote, since a `cd` may come first. If `app.toml` can't be read, they are refused for every repository. Any command that names the App's folder is refused too, and so is `rex-agent comment` with any variable set for it, or through a wrapper: it runs as one plain command. Reading comments passes. Here too the hook stops a mistake: a script, or a path in a variable, gets past it.

The same reading serves the hook's oldest rule, in every repository: a worker never stops processes by name or pattern (`pkill`, `killall`, `xargs kill`, `kill $(pgrep ...)`, `kill -1`, `kill 0`), nor by a pid that a search in the same command put in a variable or a loop (`p=$(pgrep x); kill $p`, `for p in $(pgrep x); do kill $p; done`), a recorded pid's children (`pgrep -P "$pid"`) included. A pid the worker recorded, from `$!` or a pid file, is what `kill` is for.

Other accepted limits of that reading (it guards against mistakes only): text that a substitution produces and `eval`, `sh -c` or a shell's input then runs; a command passed after a shell's `-c TEXT` for that `TEXT` to run (`sh -c 'eval "$0"' '...'`); `ksh` running a bare `TEXT` without `-c`, macOS `ksh -c- TEXT`, and `ksh +c /dev/stdin` or `ksh -eoc /dev/stdin` running its input; a `$SHELL` that is `dash` (`$SHELL` is read as `bash` and `zsh`); and a kill of pids that a search passed through a shell's `-c TEXT` (`pgrep x | zsh -c cat | while read p; do kill $p; done`). Many distinct heredoc delimiters are slow (2 to 21 s measured at ~100,000 characters, longest with many short delimiters) but still refused, and a command that exceeds the size or 60 s time limit fails closed.
