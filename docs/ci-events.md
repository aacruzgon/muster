# CI results as events

**Status: designed, not built** ([ADR 0011](decisions/0011-ci-results-as-events.md), proposed on 2026-12-29). The user decided on the two phases: a reporter first, then an optional webhook. The choices left are in [Decisions for the user](#decisions-for-the-user). Until phase 1 is built, the orchestrator reports CI by hand, as [the PR lifecycle](procedures.md#the-pr-lifecycle) says.

When a pull request's required checks are all green, or one has failed, its [procedure run](procedures.md) should move by itself, and the agents concerned should get a notice. Nobody should have to poll GitHub.

- **Phase 1, `muster report github`:** a client that waits for GitHub's events, reads the pull request, and reports evidence to its run.
- **Phase 2, `muster-hook`:** an optional process that receives GitHub's webhooks and feeds the same reporter.

`musterd` talks to GitHub in neither.

## What GitHub gives us

Checked on 2026-12-29 with `gh` 2.107.0, its source, and this repository's pull requests:

| Finding | What it means here |
| --- | --- |
| `gh event listen` is a preview, "available on `github.com` to accounts enabled for event subscriptions" | Nothing may depend on it: the [sweep](#events-and-the-sweep) works without it |
| An event is thin, may come twice, and isn't replayed if it was missed | An event is a reason to read, never a fact |
| A subscription lasts 24 hours. With `--follow --resource`, `gh` makes an expired one again by itself and reconnects a broken stream. It ends for good if the subscription is deleted or access is lost | The reporter runs `gh` as a child process and starts it again when it exits |
| The number of subscriptions an account may have is limited, and GitHub states no number. Making the same one twice returns the first | One subscription for each pull request, and a refusal is normal: that pull request is swept instead |
| The check event comes when a whole check suite completes, that is, a workflow's run | A failure is told when its workflow ends |
| `gh pr checks --required` exits 0 while a required check hasn't reported: for #1175 it listed four checks, all passing, and no `check-macos` | The required names come from the definition, and a missing one is pending |
| A queued macOS run shows its first jobs and no `check-macos` | The same |
| A draft's macOS run completes as skipped, `check-macos` included. Marking the pull request ready adds a second run on the same head | `skipped` isn't green, and only a workflow's newest run counts |
| A cancelled macOS run left `check-macos` as `failure`, in a suite whose conclusion is `cancelled` | The suite is read before its checks: a cancelled run hasn't failed |
| A fork's pull request has suites in this repository. Their branch is usually empty, but is set if a branch here has the same name | A branch's name doesn't say whose run it is ([Security](#security)) |

## Phase 1: the reporter

`muster report github [--project P] [--repo OWNER/NAME] [--once] [--dry-run] [--json]`

It runs until it is stopped. `--once` makes one pass and exits. `--dry-run` reports nothing, and prints each watched run with its pull request, its head, each required check's state and what would be reported.

### Where it runs, and as whom

- **On a machine where `gh` is signed in.** In this deployment that is the Mac, as an opt-in LaunchAgent (`deploy/install-mac.sh --reporter`), installed as [the watchdog](operations.md#the-watchdog) is, with `KeepAlive`. On Linux it is a systemd user service.
- **It isn't started with `muster run`,** which holds a task's claim for a command. The reporter holds no task.
- **It has a name of its own,** `<machine>:ci-reporter`, set with `MUSTER_AGENT` in its unit, and the machine's own token. It refuses to run as `<machine>:human`, and while `MUSTER_TASK` or `MUSTER_TOKEN` is set, so a worker can't be the reporter.
- **It passes `ci` by the rule that is there.** The step is `by = "not_author"`. The reporter never claims a task and sends no claim token, so it never joins a run's `authors`. It never uses `--force`.
- **One per project and machine,** kept by a lock file. Two on different machines do no harm ([Repeats and order](#repeats-and-order)).
- **The repository** is the project's mapped GitHub remote. `--repo` names it where there is none, or more than one.
- **When the machine sleeps,** events are missed and runs wait at `ci`. After a wake, which shows as a jump of the wall clock against the monotonic one, it starts its streams again and sweeps everything.

### Which pull requests it watches

It watches a live run if all of these hold:

- the run's pinned definition has a `check` step that names `checks`;
- the run is at that step or past it;
- an earlier step's evidence has a `pr` field of type `int`, the number.

A run at `build` isn't watched: its worker may still push, and passing `build` names the head. An open pull request with no run isn't either, since there is nowhere to put its evidence. A task that should be told of CI follows a procedure.

Muster tells the reporter when this set changes. It subscribes to its project's `step` notices and long-polls its own inbox (`GET /v1/inbox?wait=60`). After a notice it reads the live runs (`GET /v1/runs`) and each one's task. Definitions never change, so it keeps those it has read.

### The required checks

A `check` step gains one optional field:

```toml
[[step]]
name = "ci"
kind = "check"
by = "not_author"
evidence = { head = "sha" }
checks = ["check", "check-macos", "deny", "links", "openapi"]
next = "audit"
on_fail = "build"
```

- **For `musterd` they are opaque names.** It checks their form when the procedure is defined: only on a `check` step, 1 to 32 names, each at most 200 characters with no control characters, none twice. It stores them and shows them. It doesn't say who reported each one.
- **For the GitHub reporter each is a check run's name,** made by GitHub Actions. A commit status, or another app's check of the same name, doesn't count, as in [the ruleset](development/pull-requests.md#what-protects-main).
- **`audit` isn't among them.** It is the next step's work, and requiring it here would hold every run for good.
- **It is additive.** A definition without `checks` means what it means today. An older server refuses one that has it, so the server is deployed before `pr.toml` is defined again. An older client ignores the field.

### Reading GitHub

One GraphQL query reads every watched pull request: its state, whether it is a draft or from a fork, its head, and that commit's check suites with their check runs. It cost 1 point of the hour's 5,000 for four commits.

A **suite counts** if it is GitHub Actions', its run's event is `pull_request`, its branch is the pull request's, it doesn't wait for approval (`action_required`), and it is the newest of its workflow on that head. Each required check is then in one state:

| State | When |
| --- | --- |
| **green** | its suite has completed, wasn't cancelled, and the check's conclusion is `success` |
| **red** | its suite has completed, wasn't cancelled, and the conclusion is `failure` or `timed_out` |
| **cancelled** | its suite's conclusion is `cancelled`, whatever the check says |
| **pending** | anything else: no such check yet, a suite still queued or running, or a conclusion such as `skipped`, `neutral` or `stale` |

If two counted suites have a check of that name, the worse state counts, in the order red, cancelled, pending, green. A run whose workflow file is broken ends as `startup_failure`, with no checks in it. If a counted suite ended that way, every required check that is missing is red.

### What it reports, and when

The run is at `ci`, and its head is the pull request's:

| What it reads | What it does |
| --- | --- |
| Every required check is green | `step pass ID ci --evidence head=<sha>`. The run goes on to `audit`, whose task is created ready |
| One or more are red | `step fail ID ci --evidence head=<sha> --reason "<sha>: check-macos failed; check, deny, links and openapi passed"`. The run goes back to `build` |
| None is red, and one has been cancelled for 10 minutes with no newer run | `step fail`, with a reason that says the run was cancelled, not failed, and needs a re-run |
| Anything else | nothing. The run stays at `ci`, which is what pending looks like |

And around it:

| Case | What happens |
| --- | --- |
| **A new head** | The run is at `ci` or past it, and the pull request's head isn't the run's. Once two reads 30 seconds apart agree, it reports `step head ID --head <sha>`, with no claim token. A run past `ci` goes back there and its audit is void. Two reads, because GitHub may briefly answer with an older head, and Muster takes any head it hasn't seen. The wait also lets an auditor that pushed report the head first, as its author |
| **A head the run has seen before** (a branch reset to an old commit) | Muster refuses it without `--force`. The reporter logs it and leaves it to a person |
| **The head moves between the read and the report** | A pass for the old head is true of the old head. The next read reports the new one, which voids it. If somebody reported the new head first, Muster refuses the pass as stale |
| **A draft** | `check-macos` is skipped, so it is pending. `gh pr ready` starts the real run |
| **A re-run while the run is at `ci`** | The suite is running again, so its checks are pending until it completes |
| **A re-run after a failure** | The run is at `build`, so nothing is reported. The holder re-runs the checks and passes `build` again with the same head, and the reporter judges it afresh. If it passes `build` with nothing re-run, the step fails again at once, which is right |
| **A check goes red after `ci` passed** | Nothing in Muster changes. GitHub's ruleset blocks the merge, and [the merge rule](development/pull-requests.md#the-merge-rule) looks at GitHub first |
| **The pull request is closed or merged** | It is watched no more. The merge is `tools/merge-pr`'s to record |
| **The pull request is from a fork** | Nothing is reported. A person or the orchestrator does it |

The reason names checks by the definition's own names. No text from GitHub goes into it.

### Repeats and order

Reports are safe to repeat, because of what `musterd` already does:

- the same pass again, of the same round, writes nothing and answers 0;
- a second failure finds the run at `build` and is refused;
- a pass or a failure that names a head which isn't the run's is refused as stale. So the reporter names the head in a failure too (`step fail ID ci --evidence head=<sha> --reason ...`), which the gate checks and doesn't require.

Events arrive in any order, and none of it matters, since each report is judged from a fresh read. The reporter reads the run again just before it reports. A refusal for the wrong step or a stale head is an ordinary outcome: it logs it and reads again at the next wake.

### Events and the sweep

- **A stream for each watched pull request:** one child process, `gh event listen --resource <url> --event <types> --follow`, for `check_suite.status.changed`, `head.changed` and `state.changed`.
- **Whatever it prints is a wake-up,** on either output. When `gh` attaches or attaches again it says so on standard error, so the state is read after every attach without parsing that text. Wake-ups within 2 seconds share one read.
- **The sweep** reads every watched pull request, whatever the events say: every 10 minutes, and every 2 minutes for one with no stream. It finds missed events, and does the whole job if the preview is off for the account.
- **When a child exits** it is started again after 1 minute, then 2, 4, 8 and 15. A refused subscription (GitHub's limit, or no access to the preview) is logged once for each pull request, not at each try.
- **At the limit,** runs at `ci` get a stream before those past it, which need one only to notice a push.
- **Subscriptions are cleaned up.** When a run is watched no more, the reporter stops that child, by its pid, and deletes the subscription, which it finds by its resource and its three event types. Another agent's `gh event listen` for other types on that pull request has a subscription of its own and isn't touched. At a normal stop it leaves them: the next start gets the same ones back.

One process that reads GitHub every 10 minutes replaces every agent that polled.

## Who is told

| What happened | The orchestrator, subscribed to `step` and `ready` | The holder |
| --- | --- | --- |
| All green | `step`: `muster-118 pr: ci → audit (head 3f2a1c9)`, and `ready` for the new audit task | `step`, the same line (**new**) |
| Failed, or cancelled | `step`, with the reason. Also `ready`, if nobody holds the task | `sent_back`, with the reason |
| A new head after `ci` | `step` | Nothing for the task's holder. The auditor whose round is void gets `sent_back` |

- **No new notice kind.** The one new rule is for the green case: when a run passes a `check` step, its holder is sent the `step` notice without subscribing. Today the holder hears only of failures. The change is in `muster_core::run_notice`.
- **An idle worker needn't be woken by good news.** It has nothing to do, and a turn it ends sends the orchestrator a needless report. So `rex-agent` leaves a green `step` for a worker between turns in the inbox, where the worker's next prompt shows it. `sent_back` is pushed as today.
- **The orchestrator subscribes once:** `muster watch --notice step`, beside the kinds it wants kept.

## When it goes wrong

| Failure | What happens to runs | Where it shows |
| --- | --- | --- |
| The reporter is stopped, or its machine sleeps | They wait at `ci` | `muster doctor`'s new check, `reporters`, and so a `health` notice; the UI's horizon, after 4 hours at one step |
| `gh` is signed out, GitHub is down, or the rate limit is spent | They wait. It tries again, and waits as long as GitHub asks | Its log, and `reporters` once it has read nothing for 15 minutes |
| The preview is off, or the subscription limit is reached | They move up to 2 minutes later | Its log |
| `musterd` is down | It tries again. Nothing is queued: the next read says it all | [The watchdog](operations.md#the-watchdog) |
| A required name is wrong, or its workflow was removed | They wait, since a check that never reports is pending | `--dry-run` names it as never reported; the horizon |
| The orchestrator reports by hand meanwhile | Its report counts, and the reporter's repeat changes nothing | The evidence's *reported by* |
| The reporter is wrong | A run moves too early, or goes back | The evidence names `<machine>:ci-reporter`, in the UI and the events. GitHub's ruleset still blocks the merge |

- **The `reporters` check** is opt-in: `[health] reporters = ["mac:ci-reporter"]` in `musterd.toml`. It warns when a run has waited over 15 minutes at a step that names `checks` and no listed agent was seen in that time. With no run waiting it is quiet, so a Mac asleep overnight warns nobody.
- **Being seen means working.** Its inbox polls keep the reporter's `last_seen` fresh. After 15 minutes without a successful read of GitHub it makes them [passive](cli-and-api.md#the-http-api), so to `musterd` it is away, and the check covers a reporter that runs but can't do its job.
- **Its log** is JSON lines on standard error: each wake-up, verdict, report and refusal, with the task, the pull request and the head. Under launchd that is `~/Library/Logs/muster-report-github.log`.

## Phase 2: the webhook

A webhook needs no GitHub credentials, only a secret to verify each delivery's signature. Its cost is that something must be reachable from the internet. It buys one thing: results arrive while the machine with `gh` sleeps.

```mermaid
flowchart LR
  GH["GitHub"] -->|"signed POST"| F["Funnel<br/>TLS, port 443"]
  F --> H["muster-hook<br/>127.0.0.1, holds the secret only"]
  H -->|"verified facts, one file each"| S["spool"]
  S --> R["muster report github<br/>--source spool"]
  R -->|"step pass, fail, head"| M["musterd"]
```

### The listener

`muster-hook` is a binary of its own, off unless somebody installs it.

- **It holds the webhook's secret and nothing else:** no machine token, no claim, no GitHub credentials. Whoever breaks into it can write false facts to the spool, but can't reach Muster's API as a machine.
- **It runs as a system user of its own** on the server's host, in a unit that allows no outgoing connections, a read-only system, no home directories and 64 MB of memory. Installing it needs `sudo`, so the user does it.
- **It binds `127.0.0.1` only,** on a port of its own, and refuses any other address. `musterd` listens on the tailnet address, so a proxy to that port can't reach it.
- **One path, `POST /forge/github`.** In this order, each step refusing before the next:
  1. another path or method: 404 or 405;
  2. over 20 requests a second (a burst of 100) or 16 connections at once: 429 or a closed connection;
  3. no `X-Hub-Signature-256`: 401. No `Content-Length`, or one over 1 MiB: 411 or 413;
  4. the body, read within 10 seconds;
  5. the signature: HMAC-SHA256 of the exact bytes, compared in constant time, or 401. **Nothing is parsed before this;**
  6. the repository's id must be the configured one. An event type it doesn't use is answered 202 and dropped;
  7. the facts are written to the spool, and the answer is 202. GitHub waits 10 seconds at most.
- **Two secrets may be set at once,** so one can be rotated without losing deliveries.

**The spool** is a directory only `muster-hook` can write and the reporter can read, with one file for each delivery, named by the SHA-256 of its body and kept 30 days. It holds normalised facts only: numbers, commit ids, states, times, and check, workflow and branch names. No titles, bodies or people. At 10,000 files or 64 MiB the listener answers 503.

**Replays.** The signature covers the body, not the `X-GitHub-Delivery` header, so that id alone can't stop one. The body's digest can: the same body again finds its file there, and is dropped. After 30 days a replay is an old fact about an old run or head, and the ordering below ignores it.

### Reaching it

| Way | For | Against |
| --- | --- | --- |
| **Tailscale Funnel** (recommended) | Already this deployment's network; TLS is handled; no port opened on the router; the listener stays on loopback | In beta; ports 443, 8443 and 10000 only; the host's name becomes public; needs a change in the tailnet's policy, limited to that one node |
| Cloudflare Tunnel | The same shape, with a firewall in front | Another account, another daemon, and a third party that sees each body |
| A small server elsewhere, with the listener and the spool on it | Nothing at home is reachable | A machine to pay for and maintain, and a way to fetch the spool |

### From facts to a verdict, without a token

The reporter's core takes a **snapshot**: a pull request's state and head, and its newest run of each workflow with that run's checks. That is the forge-neutral interface, and GitHub is its first adapter. Phase 1 fills a snapshot from the GraphQL query, and phase 2 folds it from deliveries. The judging and reporting above are the same code.

| Event | Gives |
| --- | --- |
| `pull_request` | the head, draft or not, closed or merged, and whether it comes from a fork |
| `workflow_run` | a workflow's run and attempt on a head: started, completed, its conclusion, its suite and its head repository |
| `check_run` (`completed`) | one check's name and conclusion, and its suite |

`check_suite` isn't used. It names neither the workflow nor its checks, and a repository's webhook gets it only on completion, so it can't show that a re-run has started.

The fold doesn't depend on the order of arrival:

- a pull request's facts are ordered by its `updated_at`, so a late delivery can't bring back an old head;
- a workflow's run is ordered by its number, then its attempt, and never goes back from completed;
- a check is ordered by its id. A red check that finished before the newest attempt began is pending, since its re-run hasn't been heard of yet.

**What it can't do is look again.** GitHub doesn't redeliver a failed delivery by itself. A lost one leaves its run at `ci` until somebody redelivers it from the webhook's page, or a reporter with `gh` sweeps.

### Both at once

They may run together, and should: the webhook is prompt, and the reporter with `gh` corrects it. Each has its own agent name (`pc:ci-hook`, `mac:ci-reporter`), so the evidence says which one reported. The first report counts, and the second is a repeat or is refused ([Repeats and order](#repeats-and-order)). They need no lock and no leader.

## Security

The repository is public, so anyone may open a pull request from a fork.

**Can a fork's CI make Muster believe something false?** Not through the reporter:

- **A fork's pull request is never reported on,** green or red.
- **A run's pull request is the number its own `build` step recorded.** A stranger can't change that without a machine token.
- **A fork's run on the same commit.** Somebody may push one of our commits to a fork, on a branch of the same name, and open a pull request. GitHub then keeps that run's suite on the same commit, and its branch may look like ours. So the reporter asks GitHub which repository each run's head came from (`head_repository`), leaves out any that isn't this one, and judges what is left. It asks before every report, and whenever a workflow has more than one run on the head: one extra call each time.
- **Approval stands before all of it.** Every outside contributor's run waits for the owner. A suite that waits for approval has the conclusion `action_required`, and it is never counted for a pull request of this repository, so it can't hide the real run either.

**What stays as it is.** A branch in this repository runs its own `ci.yml`, so its author can make a check pass that shouldn't. No reader of GitHub's results can see that. The auditor reads every change to `.github/` for this reason ([CI](development/pull-requests.md#ci)). Muster's `ci` evidence says what GitHub showed, and no more.

**What the reporter can be made to do.** It runs `gh` with fixed arguments and a number and a repository that were checked, never through a shell. It takes no text from GitHub into a report, a notice or a command. Its `gh` sign-in is the user's own, on a machine that has it already, and it only reads, apart from its own event subscriptions.

**The webhook's secret.** Whoever has it can forge deliveries, and so move a run past `ci` or back. They can't pass an audit, answer a decision or merge. Keep it in a file of mode 600 or a systemd credential, 32 random bytes, and rotate it if it leaks.

## Testing

No test talks to GitHub or to the live server.

| Piece | How |
| --- | --- |
| Judging a snapshot | A pure function, with a case for each row of the tables above. The snapshots are recorded from this repository and cut to the fields used: green, a draft's skipped run beside a real one, a cancelled run with `check-macos` failed, a queued run without it |
| Order and repeats | A property test with a fixed seed: any order and repetition of wake-ups or deliveries ends in the same report. A planted mistake (a missing check counted as green) makes it fail |
| The reporter | A stand-in `gh`, written with `muster_testkit::script::write_executable`, that answers from files and prints events when told to. Muster is a test `musterd` on `MemStore`. The tests cover a pass, a failure, a new head, a head that moves mid-report, an exit of `gh`, a refused subscription, a sleep (an injected clock), and a second reporter |
| The gates | `decide_step`'s tests already cover repeats, stale heads and authors. New ones cover the form of `checks` and the holder's `step` notice |
| `muster-hook` | Over loopback: GitHub's published test vector for the signature; a wrong, missing or truncated one; a body over the cap; a slow body; a second delivery; two secrets; a full spool. One test proves that a body with a bad signature is never parsed |
| By hand, once | `muster report github --once --dry-run` against this repository, which writes nothing |

## Building it

### muster-787: the reporter

Four pull requests, in this order. The second and third can be built side by side.

1. **Contract** (`contract`): `checks` on a step, in `muster-core`'s `procedure/definition.rs`, `muster-api`'s `StepBody` and `StepView`, `openapi.yaml`, and the contract tests and goldens. An export and an import carry it. No migration, since a definition is a flexible object.
2. **Server** (`lane: server`): the holder's `step` notice (`muster-core/src/run_notice.rs`, `musterd/src/notifier.rs`), and `[health] reporters` with its doctor check (`musterd`'s configuration and doctor). Updates [Notices](notices.md) and [Operations](operations.md).
3. **The command** (`lane: cli`): `crates/muster/src/commands/report.rs`, with `report/judge.rs` (pure), `report/github.rs` (the query and its adapter) and `report/streams.rs` (the children). The CLI stays synchronous: a thread for each child and one for the inbox, into one channel. Updates [CLI and API](cli-and-api.md).
4. **This deployment** (`lane: ops`): the LaunchAgent, the systemd user unit and the installer's `--reporter`; `checks` in `procedures/pr.toml`; `rex-agent` leaving a green `step` in an idle worker's inbox; and AGENTS.md, both skills, [Procedures](procedures.md) and [Pull requests](development/pull-requests.md), which then say that the reporter reports CI and the orchestrator does it by hand only when the reporter is away.

After the merges: deploy the server, define `pr` again, install the reporter, add `reporters` to `musterd.toml`, and subscribe the orchestrator to `step`.

### muster-788: the webhook

Only if the user wants it ([below](#decisions-for-the-user), 6), after muster-787:

1. **The second source** (`lane: cli`): `--source spool --spool DIR`, the spool's format in `muster-api`, and the fold with its property test. The fixtures are deliveries recorded from a webhook on a scratch repository, with the details replaced. They also settle the payloads' fields, which GitHub's page on events doesn't list.
2. **The listener** (`lane: server`): a new crate, `crates/muster-hook`, which depends on neither `muster-store` nor the CLI.
3. **This deployment** (`lane: ops`): the system unit and its user, the runbook for Funnel, for the webhook on GitHub and for rotating the secret, and the changes to [Security](security.md) and [Topology](topology.md). The user types the `sudo` steps, changes the tailnet's policy and creates the webhook.

## Decisions for the user

1. **Where are the required checks named?** Recommended: in the procedure's definition (`checks`), so a run pins them. The other choice is to read GitHub's ruleset, which leaves nothing to keep in step but can't show a check that hasn't reported.
2. **Where does the reporter run?** Recommended: on the Mac, as a LaunchAgent, since `gh` is signed in there. CI results wait while the Mac sleeps. On the PC they wouldn't, but the PC would then hold a GitHub sign-in.
3. **Is a preview feature acceptable?** Recommended: yes, because the sweep does the same job up to 2 minutes later if GitHub withdraws it.
4. **When is a failure reported?** Recommended: when its workflow has finished. The worker then hears every failure of that workflow at once, and a re-run is never mistaken for a failure. Reporting the first red job would save up to 25 minutes on Linux, at the risk of a second push for the second failure.
5. **What happens to a cancelled run that nobody restarts?** Recommended: after 10 minutes it sends the run back, with a reason that says so. The other choice is to leave the run waiting at `ci`, where only the horizon shows it.
6. **Is the webhook built at all?** Recommended: not yet. Use the reporter for a few weeks, and build it only if results that wait for a sleeping Mac turn out to cost something. If it is built: Funnel, on the PC.
7. **Is the holder told of a green result?** Recommended: yes, in its inbox, without waking an idle worker. The other choice is to tell it only of failures, as today, and leave `musterd`'s notices unchanged.
