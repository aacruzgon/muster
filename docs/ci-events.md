# CI results as events

**Status: designed, not built** ([ADR 0011](decisions/0011-ci-results-as-events.md), proposed on 2026-12-29). The user decided on the two phases: a reporter first, then an optional webhook. Phase 1 is designed in full. Phase 2 is a sketch. The choices left are in [Decisions for the user](#decisions-for-the-user). Until phase 1 is built, the orchestrator reports CI by hand, as [the PR lifecycle](procedures.md#the-pr-lifecycle) says.

When a pull request's required checks are all green, or one has failed, its [procedure run](procedures.md) should move by itself, and the agents concerned should get a notice. Nobody should have to poll GitHub.

- **Phase 1, `muster report github`:** a client that waits for GitHub's events, reads the pull request, and reports evidence to its run.
- **Phase 2, `muster-hook`:** an optional process that receives GitHub's webhooks and feeds the same reporter. Only [a sketch](#phase-2-the-webhook-a-sketch) for now.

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
| `mergeable` is often `UNKNOWN`, because GitHub works it out only when asked: for five of eight pull requests in one query | It is read again at the next wake, and never taken for a conflict |
| A cancelled macOS run left `check-macos` as `failure`, in a suite whose conclusion is `cancelled` | The suite is read before its checks, so a cancelled run isn't reported as a failed check |
| A fork's pull request has suites in this repository. Their branch is usually empty, but is set if a branch here has the same name | A branch's name doesn't say whose run it is ([Security](#security)) |

## Phase 1: the reporter

`muster report github [--project P] [--repo OWNER/NAME] [--once] [--dry-run] [--json]`

It runs until it is stopped. `--once` makes one pass and exits; if it finds a new head, it waits the 30 seconds for [the second read](#what-it-reports-and-when). `--dry-run` reports nothing and doesn't wait. It prints each watched run with its pull request, its head, whether it has a merge conflict, each required check's state and what would be reported.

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

Muster tells the reporter when this set changes. It subscribes to its project's `step` notices and long-polls its own inbox (`GET /v1/inbox?wait=60`). After a notice, and at every [sweep](#events-and-the-sweep), it reads the live runs (`GET /v1/runs`) and each one's task, so a missed notice costs at most one sweep. Definitions never change, so it keeps those it has read.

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
- **It is additive.** A definition without `checks` means what it means today. An older client ignores the field. An older server refuses to define it, and can't read a definition that has it, so the order of [the deploy](#deploying-it-and-going-back) matters.

### Reading GitHub

One GraphQL query reads every watched pull request: its state, whether it is a draft or from a fork, `mergeable`, its head, and that commit's check suites with their check runs. It asks for `checkRuns(filterBy: {checkType: LATEST})`, since otherwise an earlier attempt's failure would come back beside its re-run, and it follows every further page of suites and checks. For eight pull requests it cost 2 points of the hour's 5,000.

A **suite counts** if it is GitHub Actions', its run's event is `pull_request`, its branch is the pull request's, it doesn't wait for approval (`action_required`), and it is the newest of its workflow on that head. Each required check is then in one state:

| State | When |
| --- | --- |
| **green** | its suite has completed and wasn't cancelled, and the check's conclusion is `success` |
| **red** | its suite has completed as `failure`, `timed_out` or `startup_failure`, and the check's conclusion is anything but `success`: it failed, ran out of time, was cancelled, or was skipped because a job it needs failed. In a suite that completed any other way but `cancelled`, a check that is `failure` or `timed_out` |
| **stopped** | its suite has completed, and it is neither green nor red: the suite was cancelled, whatever the check says, or the check is `cancelled`, `skipped`, `neutral` or `stale` |
| **pending** | its suite is queued or running, or no suite that counts has a check of that name |

So a check in a completed suite is never pending: only one that hasn't finished or hasn't appeared can wait.

- **Two suites with a check of that name:** the worse state counts, in the order red, stopped, pending, green.
- **A check that never appears** is red once every suite that counts has completed and one of them is `failure`, `timed_out` or `startup_failure`, as when a workflow file is broken. Otherwise it stays pending, and `--dry-run` says that it never reported.
- **A job past its time limit** is cancelled by GitHub. Whether its suite then ends as `failure` or `cancelled` wasn't checked, and needn't be: the first makes it red, the second stopped.

### What it reports, and when

The run is at `ci`, and its head is the pull request's:

| What it reads | What it does |
| --- | --- |
| Every required check is green | `step pass ID ci --evidence head=<sha>`. The run goes on to `audit`, whose task is created ready |
| One or more are red | `step fail ID ci --evidence head=<sha> --reason "<sha>: check-macos failed; check, deny, links and openapi passed"`. The run goes back to `build` |
| None is red, and one has been stopped for 10 minutes | `step fail` in the same way. The reason says what GitHub shows, such as `check-macos was cancelled or timed out, and nothing has run since` or `check-macos was skipped: the pull request is a draft`. It never says that a check didn't fail |
| Anything else | nothing. The run stays at `ci`, which is what pending looks like |

**The 10 minutes** count from the later of two recorded times: when the suite completed, by GitHub, and when the run entered this round of `ci` (`since`). A restart or `--once` doesn't start them again. The reporter wakes itself when they end, instead of waiting for the next sweep.

And around it:

| Case | What happens |
| --- | --- |
| **A new head** | The run is at `ci` or past it, and the pull request's head isn't the run's. Once two reads 30 seconds apart agree, it reports `step head ID --head <sha>`, with no claim token. A run past `ci` goes back there and its audit is void. Two reads, because GitHub may briefly answer with an older head, and Muster takes any head it hasn't seen. The wait also lets an auditor that pushed report the head first, as its author. A new head at `ci` itself sends no `step` notice, so another reporter learns of it from its next read of the run |
| **A head the run has seen before** (a branch reset to an old commit) | Muster refuses it without `--force`. The reporter logs it and leaves it to a person |
| **The head moves between the read and the report** | A pass for the old head is true of the old head. The next read reports the new one, which voids it. If somebody reported the new head first, Muster refuses the pass as stale |
| **A draft** | `check-macos` is skipped, so it is stopped, and after 10 minutes at `ci` the run goes back with that reason. `gh pr ready` before that starts the real run |
| **A merge conflict** | GitHub starts no `pull_request` workflow while there is one, so a head pushed with a conflict never gets checks. When `mergeable` is `CONFLICTING` and no suite counts for the head, the reporter logs it and `--dry-run` shows it. The run waits. Whether it should go back instead is [decision 8](#decisions-for-the-user) |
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

Events arrive in any order, and none of it matters, since each report is judged from a fresh read. **The order of the reads does matter.** A red result read before the holder re-ran the checks must not fail the round that the holder then opened with the same head. So for each report:

1. read the run: its step, round and head;
2. read GitHub, and judge;
3. read the run again. If its step, round or head has changed, throw the judgement away and start over.

What is judged was then read after the round began, whatever the two machines' clocks say. A refusal for the wrong step or a stale head is an ordinary outcome: it logs it and reads again at the next wake.

### Events and the sweep

- **A stream for each watched pull request:** one child process, `gh event listen --resource <url> --event <types> --follow`, for `check_suite.status.changed`, `head.changed` and `state.changed`.
- **Whatever it prints is a wake-up,** on either output. When `gh` attaches or attaches again it says so on standard error, so the state is read after every attach without parsing that text. Wake-ups within 2 seconds share one read.
- **The sweep** reads the live runs and then every watched pull request, whatever the events say: every 10 minutes, and every 2 minutes for one with no stream. It finds missed events, and does the whole job if the preview is off for the account.
- **When a child exits** it is started again after 1 minute, then 2, 4, 8 and 15. A refused subscription (GitHub's limit, or no access to the preview) is logged once for each pull request, not at each try.
- **At the limit,** runs at `ci` get a stream before those past it, which need one only to notice a push.
- **Subscriptions are cleaned up.** When a run is watched no more, the reporter stops that child, by its pid, and deletes the subscription, which it finds by its resource and its three event types. Another agent's `gh event listen` for other types on that pull request has a subscription of its own and isn't touched. Two reporters under one GitHub account share theirs, and a deletion ends the other's stream too: if it still watches, it subscribes again when it restarts the child. At a normal stop it leaves them: the next start gets the same ones back.

One process that reads GitHub every 10 minutes replaces every agent that polled.

## Who is told

| What happened | The orchestrator, subscribed to `step` and `ready` | The holder |
| --- | --- | --- |
| All green | `step`: `muster-118 pr: ci → audit (head 3f2a1c9)`, and `ready` for the new audit task | `step`, the same line (**new**) |
| Failed, or cancelled | `step`, with the reason. Also `ready`, if nobody holds the task | `sent_back`, with the reason |
| A new head after `ci` | `step` | Nothing for the task's holder. The auditor whose round is void gets `sent_back` |

- **No new notice kind.** The one new rule is for the green case: when a run passes a `check` step, its holder is sent the `step` notice without subscribing. Today the holder hears only of failures. The change is in `muster_core::run_notice`.
- **An idle worker needn't be woken by good news.** It has nothing to do, and a turn it ends sends the orchestrator a needless report. So `rex-agent` leaves a green `step` in the worker's inbox, where the next prompt's hook, or a Codex worker's watcher, finds it. `sent_back` is pushed as today.
  - **How it knows one.** A pushed `rex` line carries no kind, only `[muster #1843] muster-118 pr: ci → audit (head 3f2a1c9)`. `rex-agent` already knows lease notices by their wording, and does the same here: the line names the task of the worker's own live claim and has the form `<procedure>: <step> → <step>`, without `failed` or `reset`. A test on each side pins the wording. A line it doesn't recognise is delivered, which costs a turn and loses nothing.
  - **It isn't recorded as delivered.** The inbox leaves out numbers in `rex-agent`'s log of delivered notices, so a green `step` is kept out of that log, and only noted in the worker's run log.
- **The orchestrator subscribes once:** `muster watch --notice step`, beside the kinds it wants kept.

## When it goes wrong

| Failure | What happens to runs | Where it shows |
| --- | --- | --- |
| The reporter is stopped, or its machine sleeps | They wait at `ci` | `muster doctor`'s new check, `reporters`, and so a `health` notice; the UI's horizon, after 4 hours at one step |
| `gh` is signed out, GitHub is down, or the rate limit is spent | They wait. It tries again, and waits as long as GitHub asks | Its log, and `reporters` once it has read nothing for 15 minutes |
| The preview is off, or the subscription limit is reached | They move up to 2 minutes later | Its log |
| `musterd` is down | It tries again. Nothing is queued: the next read says it all | [The watchdog](operations.md#the-watchdog) |
| A required name is wrong, or its workflow was removed | They wait, since a check that never reports is pending | `--dry-run` names it as never reported; the horizon |
| The pull request has a merge conflict, so no checks start | They wait | Its log, `--dry-run`, and the horizon |
| `musterd` is rolled back to a version that doesn't know `checks` | Those that follow the new definition can't move | [Deploying it, and going back](#deploying-it-and-going-back) |
| The orchestrator reports by hand meanwhile | Its report counts, and the reporter's repeat changes nothing | The evidence's *reported by* |
| The reporter is wrong | A run moves too early, or goes back | The evidence names `<machine>:ci-reporter`, in the UI and the events. GitHub's ruleset still blocks the merge |

- **The `reporters` check** is opt-in: `[health] reporters = ["mac:ci-reporter"]` in `musterd.toml`. It warns when a run has waited over 15 minutes at a step that names `checks` and no listed agent was seen in that time. With no run waiting it is quiet, so a Mac asleep overnight warns nobody.
- **Being seen means working.** Every request but a [passive](cli-and-api.md#the-http-api) `GET` refreshes an agent's `last_seen`, and a write can't be passive. So the reporter has two modes:
  - **Working:** its last good read of GitHub is under 15 minutes old. Its requests are ordinary, and it moves its inbox's read position on (`POST /v1/inbox/read`) after each batch. Otherwise the long poll would answer at once with the same notices, and the unread-inboxes check would warn.
  - **Away:** 15 minutes have passed without a good read, or it has just started and has had none. Then **every** request is a passive `GET`: the runs, the tasks and the inbox, which it polls with `after=` to keep its place without a write. It subscribes, moves the read position and reports only after the next good read. So neither a notice that arrives meanwhile nor launchd restarting it over and over makes it look alive.
- **Its log** is JSON lines on standard error: each wake-up, verdict, report and refusal, with the task, the pull request and the head. Under launchd that is `~/Library/Logs/muster-report-github.log`.

## Phase 2: the webhook, a sketch

This part isn't ready to build. It says what phase 2 is for, its shape, and what a full design must settle. muster-788 starts with that design, if the user wants the webhook at all ([decision 6](#decisions-for-the-user)).

A webhook needs no GitHub credentials, only a secret to verify each delivery's signature. Its cost is that something must be reachable from the internet. It buys one thing: results arrive while the machine with `gh` sleeps.

**The shape.** GitHub posts to a public address, such as Tailscale Funnel's, which passes the request to `muster-hook` on the server's host. That is a small process of its own, which holds the webhook's secret and neither a machine token nor GitHub credentials. It checks the signature of the raw body before it parses anything, and writes normalised facts to a spool. `muster report github` reads the spool as a second source and reports as in phase 1. `musterd` isn't involved.

**What phase 1 must keep possible:**

- **Judging is a pure function of a snapshot:** a pull request's state and head, and the newest run of each workflow with its checks. It knows neither `gh` nor GraphQL. This is the forge-neutral interface, and `gh` is its first source.
- **Reports are safe from two reporters at once,** each under its own agent name, with no lock and no leader ([Repeats and order](#repeats-and-order)). The webhook would be the prompt one, and the reporter with `gh` would correct it.
- **`checks` stays opaque to `musterd`,** and no code about a forge goes into it.

**What the full design must settle:**

1. **Attempts.** Facts that arrive one by one can mix two attempts of a run. A check may count, green or red, only if it belongs to the newest attempt, or if that attempt's run concluded `success`. Otherwise a green check of attempt 1 could pass a run whose attempt 2 failed it.
2. **A re-run that waits for a runner.** `workflow_run: requested` isn't sent for a re-run, and `in_progress` comes only when a runner starts. Until some event is confirmed to come when a re-run is queued (`workflow_job: queued` or `check_run: created`), this source may never fail a round on a result that finished before the round's `since`.
3. **Lost deliveries.** GitHub doesn't redeliver a failed one by itself, and without a token the listener can't look again. The reporter with `gh` stays as the remedy.
4. **Floods.** A rate limit that comes before the signature is shared by everybody, so a flood can push out GitHub's own deliveries. Again the reporter with `gh` is the remedy, and the design has to say so.
5. **What the process can reach.** A unit's `IPAddressDeny=` filters both directions. A listener that must accept loopback connections could also open them, and SurrealDB listens on loopback. One way is a socket unit that hands the listener in, with every address denied to the service; another is a system call filter on `connect`. Whichever is chosen, a check on the host has to show that the process can't connect to loopback. Until then nobody should say that it has no way out.
6. **The spool.** Each file is written under a temporary name, synced, then linked to its final name without replacing. Its name is the body's digest, because the signature covers the body and not the `X-GitHub-Delivery` header, so only the body can show a replay. The design also needs a rule for two `pull_request` facts with the same `updated_at`.
7. **The payloads.** GitHub's page on events doesn't list the fields of the check and workflow events. The design starts from deliveries recorded on a scratch repository.
8. **The way in.** Funnel is the likely choice, as this deployment's network already. It is in beta, serves ports 443, 8443 and 10000 only, makes the host's name public, and needs a change in the tailnet's policy. A tunnel from another provider, or a small server elsewhere, are the others.

## Security

The repository is public, so anyone may open a pull request from a fork.

**Can a fork's CI make Muster believe something false?** Not through the reporter:

- **A fork's pull request is never reported on,** green or red.
- **A run's pull request is the number its own `build` step recorded.** A stranger can't change that without a machine token.
- **A fork's run on the same commit.** Somebody may push one of our commits to a fork, on a branch of the same name, and open a pull request. GitHub then keeps that run's suite on the same commit, and its branch may look like ours. So the reporter asks GitHub which repository each run's head came from (`head_repository`), leaves out any that isn't this one, and judges what is left. It asks before every report, and whenever a workflow has more than one run on the head: one extra call each time.
- **Approval stands before all of it.** Every outside contributor's run waits for the owner. A suite that waits for approval has the conclusion `action_required`, and it is never counted for a pull request of this repository, so it can't hide the real run either.

**What stays as it is.** A branch in this repository runs its own `ci.yml`, so its author can make a check pass that shouldn't. No reader of GitHub's results can see that. The auditor reads every change to `.github/` for this reason ([CI](development/pull-requests.md#ci)). Muster's `ci` evidence says what GitHub showed, and no more.

**What the reporter can be made to do.** It runs `gh` with fixed arguments and a number and a repository that were checked, never through a shell. It takes no text from GitHub into a report, a notice or a command. Its `gh` sign-in is the user's own, on a machine that has it already, and it only reads, apart from its own event subscriptions.

**The webhook's secret,** if phase 2 is built: whoever has it can forge deliveries, and so move a run past `ci` or back. They can't pass an audit, answer a decision or merge.

## Testing

No test talks to GitHub or to the live server.

| Piece | How |
| --- | --- |
| Judging a snapshot | A pure function, with a case for each row of the tables above. The snapshots are recorded from this repository and cut to the fields used: green, a draft's skipped run beside a real one, a cancelled run with `check-macos` failed, a queued run without it. Made by hand: a cancelled check in a failed suite, in a cancelled one and in a successful one; a check skipped because a job it needs failed; a broken workflow file; a conflict with no suites. One test goes through every pair of a suite's and a check's conclusion, and none in a completed suite is pending |
| Order and repeats | A property test with a fixed seed: any order and repetition of wake-ups ends in the same report, and a re-run and a new round between any two reads never fail that round on the old result. Two planted mistakes make it fail: a missing check counted as green, and the second read of the run left out |
| The reporter | A stand-in `gh`, written with `muster_testkit::script::write_executable`, that answers from files and prints events when told to. Muster is `Rig::surreal()` of the CLI's contract tests (`crates/muster/tests/contract/rig.rs`): the real router over the real store, on a throwaway SurrealDB. `MemStore` keeps no procedures, so it can't serve here. CI sets `MUSTER_REQUIRE_SURREAL=1`, so these tests can't be skipped there. They cover a pass, a failure, a new head, a head that moves mid-report, an exit of `gh`, a refused subscription, a sleep and the 10 minutes (an injected clock), and a second reporter |
| Being away | On the same rig: with `gh` failing, the reporter starts, gets notices and polls, and its `last_seen` doesn't move. After a good read it does |
| The gates | `decide_step`'s tests already cover repeats, stale heads and authors. New ones cover the form of `checks` and the holder's `step` notice |
| By hand, once | `muster report github --once --dry-run` against this repository, which writes nothing |

## Building it

### muster-787: the reporter

Four pull requests, in this order. The second and third can be built side by side.

1. **Contract** (`contract`): `checks` on a step, in `muster-core`'s `procedure/definition.rs`, `muster-api`'s `StepBody` and `StepView`, `openapi.yaml`, and the contract tests and goldens; and the doctor check's name, `DoctorCheck::Reporters` in `muster-api/src/response.rs`, with its schema and its wire-name test. An export and an import carry `checks`. No migration, since a definition is a flexible object.
2. **Server** (`lane: server`): the holder's `step` notice (`muster-core/src/run_notice.rs`, `musterd/src/notifier.rs`), and what the `reporters` check does: `[health] reporters` in the configuration, and `musterd/src/doctor.rs`. Updates [Notices](notices.md) and [Operations](operations.md).
3. **The command** (`lane: cli`): `crates/muster/src/commands/report.rs`, with `report/judge.rs` (pure), `report/github.rs` (the query and its adapter) and `report/streams.rs` (the children). The CLI stays synchronous: a thread for each child and one for the inbox, into one channel. Updates [CLI and API](cli-and-api.md).
4. **This deployment** (`lane: ops`): the LaunchAgent, the systemd user unit and the installer's `--reporter`; `checks` in `procedures/pr.toml`; `rex-agent` leaving a green `step` in the worker's inbox ([how](#who-is-told)); and AGENTS.md, both skills, [Procedures](procedures.md) and [Pull requests](development/pull-requests.md), which then say that the reporter reports CI and the orchestrator does it by hand only when the reporter is away.

#### Deploying it, and going back

1. Deploy `musterd` and the CLI with slices 1 to 3.
2. Define `pr` again, with `checks`. New runs follow it, and live runs keep their version.
3. Install the reporter, add `reporters` to `musterd.toml`, and subscribe the orchestrator to `step`.

**After step 2, `musterd` can't simply go back to a binary from before slice 1.** That one refuses fields it doesn't know when it reads a definition from the store too, not only when one is defined. So every run that follows the new version stops there: its steps can't be passed, failed or gated. A definition can't be deleted. So let the new server run for a few days before step 2, and roll back after it only to a binary that has slice 1. If an older one is unavoidable, first detach the runs of the new version (`muster procedure detach`) and close their tasks by hand. Even then the older `musterd admin verify`, which reads every definition, fails, and with it the hourly restore test, until the newer binary is back. Before step 2 a rollback needs nothing. After step 3, take `reporters` out of `musterd.toml` before going back to a binary from before slice 2, which refuses to start on a setting it doesn't know.

### muster-788: the webhook

Only if the user wants it ([decision 6](#decisions-for-the-user)), after muster-787 has run for a few weeks. Its first pull request is the full design, which answers [the eight points above](#phase-2-the-webhook-a-sketch) from recorded deliveries. The slices follow from it: the second source in the reporter, the listener in a crate of its own, then the unit, the runbook, and the changes to [Security](security.md) and [Topology](topology.md). The user types the `sudo` steps, changes the tailnet's policy and creates the webhook.

## Decisions for the user

1. **Where are the required checks named?** Recommended: in the procedure's definition (`checks`), so a run pins them. The other choice is to read GitHub's ruleset, which leaves nothing to keep in step but can't show a check that hasn't reported.
2. **Where does the reporter run?** Recommended: on the Mac, as a LaunchAgent, since `gh` is signed in there. CI results wait while the Mac sleeps. On the PC they wouldn't, but the PC would then hold a GitHub sign-in.
3. **Is a preview feature acceptable?** Recommended: yes, because the sweep does the same job up to 2 minutes later if GitHub withdraws it.
4. **When is a failure reported?** Recommended: when its workflow has finished. The worker then hears every failure of that workflow at once, and a re-run is never mistaken for a failure. Reporting the first red job would save up to 25 minutes on Linux, at the risk of a second push for the second failure.
5. **What happens when a required check was cancelled or skipped, and nothing runs again?** That covers a job that ran out of time and a pull request still a draft. Recommended: after 10 minutes the run goes back, with a reason that says so. The other choice is to leave the run waiting at `ci`, where only the horizon shows it.
6. **Is the webhook built at all?** Recommended: not yet. Use the reporter for a few weeks, and build it only if results that wait for a sleeping Mac turn out to cost something. Phase 2 is only a sketch until then, and its full design would come to the user first.
7. **Is the holder told of a green result?** Recommended: yes, in its inbox, without waking the worker. The other choice is to tell it only of failures, as today, and leave `musterd`'s notices unchanged.
8. **Does a merge conflict send the run back?** Recommended: yes, after the same 10 minutes, with a reason that says to merge `main`: no checks will start until somebody does, and that is the holder's work. Until this is answered, the design only logs and shows it.
