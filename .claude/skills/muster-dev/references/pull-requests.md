# Checks, pull requests, audits and merges

The rules are in [Pull requests and CI](../../../../docs/development/pull-requests.md) and the
[audit procedure](../../../../docs/development/audit.md); this page is what to do, in order.

## Checks

CI runs on GitHub-hosted runners: [`ci.yml`](../../../../.github/workflows/ci.yml) on Linux for every
pull request, drafts included, and [`macos.yml`](../../../../.github/workflows/macos.yml) on Apple
Silicon once a pull request is ready. `ci.yml` runs on every push to `main`; `macos.yml` runs there
one at a time, and a newer push replaces a run that is still waiting, so it can skip a commit. A new
push cancels the pull request's older run. A label change starts no run.

| Job | Runs | Required |
| --- | --- | --- |
| `scope` | reads which paths the pull request changes, for the jobs after it | through `check` |
| `lint`, `test` (3 shards), `backup`, `scripts` | fmt, clippy `-D warnings` and `cargo doc -D warnings`; the tests (cargo-nextest, then the doc-tests) with SurrealDB 4.0.1 and `MUSTER_REQUIRE_SURREAL=1`; the backup jobs' tests; the tests of `tools/` and the CI scripts. In a pull request that changes nothing Rust reads, only `scripts` and, if they changed, `backup` ([which paths](../../../../docs/development/pull-requests.md#what-a-pull-request-without-rust-runs)) | through `check` |
| `check` | whether each job above passed or had nothing to do | yes |
| `check-macos` | the same for macOS's clippy and tests (not the job `musterd`, which only a push to `main` runs, for the deploy); skipped on a draft ([macOS](../../../../docs/development/pull-requests.md#macos)) | yes |
| `deny` | `cargo deny` | yes |
| `links` | [no personal or setup details](../../../../docs/development/privacy.md#the-check) in what a pull request adds, its commit messages, title and body included; every commit [signed, and signed off](../../../../CONTRIBUTING.md#sign-off-every-commit), except the owner's in a pull request the owner opened; every relative link and anchor in the Markdown (lychee, offline) | yes |
| `openapi` | `openapi.yaml` is what the code generates, is 3.2.0, and oasdiff finds no break in `/v1` | yes |

`audit`, the auditor's commit status, is the sixth required check.

**What runs where** ([Pull requests and CI](../../../../docs/development/pull-requests.md#what-runs-where)):

**On the Mac, workers and auditors run only light checks.** The 18 GiB Mac froze under parallel
builds (2026-12-10), so there they run only:

- `cargo fmt --all --check`;
- targeted tests of what changed, `mac-cargo-lock cargo test -p <crate> <filter>`.

`mac-cargo-lock` (`~/.local/bin` on this deployment's Mac, not in the repo) holds one of two
shared build slots for the command, and sets line-tables-only debug info, unpacked split debug
info and `CARGO_BUILD_JOBS=6` unless you set them. It waits for a free slot.

**CI runs the workspace-wide checks,** `cargo test`, `cargo clippy`, `cargo doc` and
`cargo deny`. Never run them on the Mac.

**Heavier work that CI can't do runs on the PC:** a migration on a copy of real data, strace
proofs, load runs, and anything that needs the PC's own setup. It uses scratch ports and scratch
directories ([scratch servers](machines.md#scratch-servers)), builds with `CARGO_BUILD_JOBS=8` or
fewer at low priority, one workspace build at a time (check
`pgrep -af 'cargo (test|build|clippy)'` first), and never touches the live server. An auditor reads CI's results, and may run these
checks on the PC when its audit needs them.

A draft's CI runs nothing on macOS: `gh pr ready <n>` starts it, or, before that,
`gh workflow run macos.yml --ref agent/<name>`. Without a PR, the same with `ci.yml` runs Linux.

**Reading CI:**

```sh
gh pr checks <n>                                   # the required checks on the head
gh run list --branch agent/<name> --limit 5        # every run on the branch
gh run view <run-id> --log-failed                  # only the failing steps' logs
```

## Tests

Server, store and fault tests run against real SurrealDB 4.0.1, never a mock
([Testing](../../../../docs/testing.md)): `muster-testkit`'s `ScratchServer` starts a throwaway
`surreal start` on a free port of Muster's block, 23000 to 24499, with production's
namespace, users and flags, and removes it on drop. It finds the binary through
`MUSTER_SURREAL_BIN`, then `surreal` on `PATH`; with none, a test that needs one is skipped
unless `MUSTER_REQUIRE_SURREAL=1`. On this deployment's Mac the binary is
`~/.local/opt/muster/surreal-4.0.1`, on the PC `~/.local/opt/surreal-4.0.1/surreal`.

`T0`'s `MemStore` lets server and CLI tests run without a database; nothing about atomicity is
tested on it. Follow the [test rules](../../../../docs/development/rust-style.md#tests): a negative
test proves its stimulus arrived, a race test proves its contenders overlapped. A test that runs
the `musterd` binary starts it with `muster_testkit::sandbox::Sandbox::command`
([A test's `musterd`](../../../../docs/testing.md)).

## Opening the pull request

```sh
python3 -I -B .github/scripts/privacy_check.py --base origin/main   # what you are about to push
python3 -I -B .github/scripts/privacy_check.py --text <file>        # the body, and any comment later
python3 -I -B .github/scripts/signoff_check.py --base origin/main --owner   # every commit is signed
git push origin HEAD:agent/<name>
gh pr create --draft --base main --title "<type>(<scope>): <summary>" --body-file <file> \
  --label "type: <type>" --label "lane: <lane>" --label "phase: <n>" \
  --label "audit: needed" --label "agent: claude"
```

The body follows [`.github/pull_request_template.md`](../../../../.github/pull_request_template.md)
(**Task:** with the Muster task id and no issue, What and why, Checks, Notes for the auditor). The title becomes the merge commit's
subject on `main`. Write long text to a file and pass `--body-file`: in double quotes the shell
runs any backticks or `$(...)` in it, and `rex-agent`'s guard hook refuses a merge or a kill by
pattern found there.

**Comments on GitHub** go through `rex-agent comment`, which posts under the App's name, never as the
owner ([how](../../../../docs/operations.md#how-agents-post-on-github)). The file must be in your
worktree or share folder:

```sh
rex-agent comment <n> --body-file <file>                   # on a pull request
rex-agent comment <n> --reply-to <id> --body-file <file>   # an answer to a comment on the code
rex-agent comment <n> --review <file.json>                 # a review, with comments on the code
rex-agent comment --issue <n> --body-file <file>           # on an issue
```

If it refuses, put the text in your report. A comment by the App is an agent's text, like a note.

**Comments that people write** on your pull request may reach you as notes: a `comment` is a request by
somebody who can write here, and an `outside` note is a stranger's, whose text you don't get
([what to do with each](../../../../AGENTS.md#comments-on-your-pull-request)).

When the work is done and CI is green: finish the body, then `gh pr ready <n>`, which starts the
macOS run. Fix what fails there too.

## A task that follows the `pr` procedure

`muster show "$MUSTER_TASK"` prints a `run` for one. Everything above and below still holds; the
difference is that each step is passed with evidence, and the run closes the task
([the PR lifecycle](../../../../docs/procedures.md#the-pr-lifecycle)):

```sh
# the worker, once its work is pushed and the pull request is ready; no need to wait for CI
muster step pass "$MUSTER_TASK" build --evidence pr=<n> --evidence head="$(git rev-parse HEAD)" \
  --evidence branch=agent/<name> --report "<your report>"
# the worker, after any later push that isn't followed by another `build` pass
muster step head "$MUSTER_TASK" --head "$(git rev-parse HEAD)"
# CI: the reporter passes or fails `ci` by itself. The orchestrator does it by hand only while
# the reporter is away or not installed, or when the run follows a version of `pr` whose `ci` step
# names no `checks` (`muster show <id>` prints the version, `muster procedure show pr --version <n>`
# its checks): it passes once every CI run on the head is success or skipped
muster step pass <id> ci --evidence head=<sha>
muster step fail <id> ci --reason "<what failed>"
# the auditor, on the audited task (<id>), one of: verdict pass, verdict fail, the fix it pushed
muster step pass <id> audit --evidence head=<sha>
muster step fail <id> audit --reason "<the must-fix findings>"
muster step head <id> --head <sha>
# the orchestrator: the merge, which closes the task
tools/merge-pr <id>
```

Changing the procedure is a pull request to `procedures/`; after the merge the orchestrator defines
the new version with `muster procedure define procedures/pr.toml --project muster`, from the
repository's root. Live runs keep the version they started with.

## Labels

From [Labels](../../../../docs/development/pull-requests.md#labels) and `.github/labels.tsv`:

- one `type:`, matching the title's type;
- the task's `phase:` and, for a lane task, its `lane:`;
- **`contract`** for a change to a shared contract (core types, the `Store` trait, the API).
  A contract task (a `K` row of the roadmap) carries `contract` and **no** `lane:` label;
- `audit: needed` at opening (the auditor moves it to `audit: changes` or `audit: passed`);
- the worker's `agent: claude`, `agent: codex` or `agent: agy`;
- **`breaking`** for anything that breaks `/v1`, the schema or the CLI's JSON. Since Gate 3
  the label lets nothing through CI: `openapi` fails every break in `/v1`
  ([Versioning](../../../../docs/versioning.md#cli-and-server-compatibility));
- `decision` for work that waits on the user.

## Audit and merge

**The audit** ([procedure](../../../../docs/development/audit.md)) is done by a separate
worker, never the author. It reads CI's results,
runs the [checks that fit](#checks) the Mac or the PC, reads every changed line against the docs, writes missing tests, pushes fixes (each with a test
that fails first) to the PR's branch, comments its report (`rex-agent comment <n> --body-file <file>`), and
sets the status on the head it audited:

```sh
gh api repos/aacruzgon/muster/statuses/"$(gh pr view <n> --json headRefOid -q .headRefOid)" \
  -f state=success -f context=audit -f description="<auditor>: no must-fix findings"
```

`failure` and `audit: changes` if a must-fix finding remains. An audit that serves a procedure's run
also gives its [verdict](../../../../docs/development/audit.md#verdicts) to Muster, and an auditor
that pushed a fix sets no status: a fresh one takes the next round. A status belongs to one commit:
**any later push (an author's fix, a merge of `main`, `gh pr update-branch`) needs a re-audit**,
usually a short one of what changed. Only auditors set `audit`; the orchestrator never does.

**The merge rule.** The orchestrator merges, one PR at a time, when all of these hold:

1. every CI run on the head is `success` or `skipped`: none failed, cancelled or in progress
   (`gh run list --commit <sha>`); never judge by the newest run alone;
2. `gh pr checks <n>` shows `check`, `check-macos`, `deny`, `links` and `openapi` passing; a
   `check-macos` that says `skipping` is a draft's, and isn't enough;
3. `audit` is `success` on the current head, created by the account, not by
   `github-actions[bot]`, and the auditor's report is on the PR:

   ```sh
   gh api repos/aacruzgon/muster/commits/<head sha>/statuses \
     --jq '.[] | select(.context == "audit") | [.state, .creator.login, .description] | @tsv'
   ```

4. no must-fix finding is open, and nothing in the report is a decision for the user (if one
   is, ask the user first).

A pull request opened by anyone but the owner or Dependabot also needs the owner's explicit go-ahead
in the conversation, also if its author can write to the repository. One by anybody who can't write is
only read, never checked out or run
([outside pull requests](../../../../docs/development/pull-requests.md#outside-pull-requests)).

Then `gh pr merge <n> --merge` (a merge commit; never squash), or `tools/merge-pr <task>` for a task
that follows the `pr` procedure ([Tools](../../../../tools/README.md#merge-pr)). Watch `main`'s CI (a cancelled macOS run with no job
run was replaced, not red: read a later commit's), and close a task
with no run (`rex-agent close NAME --done`, or `muster close ID --force --report -` if nobody holds
it). A run closes its own task: there, `rex-agent close NAME` without `--done`.
Before the day's first merge, read the [nightly results](../../../../docs/development/pull-requests.md#nightly-and-weekly-results).
A red `main` is fixed before anything else merges.
