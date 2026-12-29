# CI results as events

**Status: designed, not built** ([ADR 0011](decisions/0011-ci-results-as-events.md), proposed on 2026-12-29). The user decided on the two phases, a reporter first, then an optional webhook, and that the reporter runs on the server's host. Phase 1 is designed in full. Phase 2 is a sketch. The choices left are in [Decisions for the user](#decisions-for-the-user). Until phase 1 is built, the orchestrator reports CI by hand, as [the PR lifecycle](procedures.md#the-pr-lifecycle) says.

When a pull request's required checks are all green, or one has failed, its [procedure run](procedures.md) should move by itself, and the agents concerned should get a notice. Nobody should have to poll GitHub.

- **Phase 1, `muster report github`:** a client that waits for GitHub's events, reads the pull request, and reports evidence to its run.
- **Phase 2, `muster-hook`:** an optional process that receives GitHub's webhooks and feeds the same reporter. Only [a sketch](#phase-2-the-webhook-a-sketch) for now.

`musterd` talks to GitHub in neither.

## What GitHub gives us

Checked on 2026-12-29 with `gh` 2.107.0, its source, this repository's pull requests, and GitHub's pages on [event streams](https://docs.github.com/en/integrations/how-tos/using-github-event-streams) and [fine-grained tokens](https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/creating-a-personal-access-token):

| Finding | What it means here |
| --- | --- |
| `gh event listen` is a preview, "available on `github.com` to accounts enabled for event subscriptions" | Nothing may depend on it: the [sweep](#events-and-the-sweep) works without it |
| An event is thin, may come twice, and isn't replayed if it was missed | An event is a reason to read, never a fact |
| A subscription lasts 24 hours. With `--follow --resource`, `gh` makes an expired one again by itself and reconnects a broken stream. It ends for good if the subscription is deleted or access is lost | The reporter runs `gh` as a child process and starts it again when it exits |
| A token may have 100 subscriptions at once, each for one pull request. One more is refused (422). Making the same one twice returns the first | [Four streams](#events-and-the-sweep) stay far below that, and a refusal only means that the pull request is swept instead |
| Event streams take a personal access token whose user can read the pull request. The preview is enabled for each account | The reporter's own token can listen, once the owner's account has the preview |
| **A fine-grained token can't call the Checks API,** and has no "Checks" permission to grant. "Actions: read" covers workflow runs and their jobs | The reporter reads [jobs, not check runs](#reading-github). For three macOS runs of this repository, one cancelled, one skipped and one stopped in the queue, the jobs had the names and conclusions that the checks show |
| One `gh event listen` holds 27 MiB of memory (on macOS) | Only a few run at once |
| The check event comes when a whole check suite completes, that is, a workflow's run | A failure is told when its workflow ends |
| `gh pr checks --required` exits 0 while a required check hasn't reported: for #1175 it listed four checks, all passing, and no `check-macos` | The required names come from the definition, and a missing one is pending |
| A queued macOS run shows its first jobs and no `check-macos` | The same |
| A draft's macOS run completes as skipped, `check-macos` included. Marking the pull request ready adds a second run on the same head | `skipped` isn't green, and only a workflow's newest run counts |
| `mergeable` is often `UNKNOWN`, because GitHub works it out only when asked: for five of eight pull requests in one query | It is read again at the next wake, and never taken for a conflict |
| A cancelled macOS run left `check-macos` as `failure`, in a workflow run whose conclusion is `cancelled` | The workflow run is read before its jobs, so a cancelled one isn't reported as a failed check |
| A fork's pull request has its workflow runs in this repository. Their branch may have the name of a branch here | A branch's name doesn't say whose run it is ([Security](#security)) |

## Phase 1: the reporter

`muster report github [--project P] [--repo OWNER/NAME] [--token-file FILE] [--once] [--dry-run] [--json]`

It runs until it is stopped. `--once` makes one pass and exits; if it finds a new head, it waits the 30 seconds for [the second read](#what-it-reports-and-when). `--dry-run` reports nothing and doesn't wait. It prints each watched run with its pull request, its head, whether it has a merge conflict, each required check's state and what would be reported.

### Where it runs, and as whom

- **On the server's host, beside `musterd`** (decided by the user on 2026-12-29). That machine is always on, so a result is recorded when it arrives. It is a user unit of its own, `muster-report-github.service`, installed only if asked for ([Installing it](#installing-it)). Stopping one doesn't stop the other, and `musterd` still never talks to GitHub.
- **On a Mac that runs `musterd`** ([Quick start on macOS](quickstart-macos.md)) it is a LaunchAgent with `KeepAlive`, beside `musterd`'s. In fact any machine that reaches `musterd` can run it.
- **It isn't started with `muster run`,** which holds a task's claim for a command. The reporter holds no task.
- **It has a name of its own,** `<machine>:ci-reporter`, so `pc:ci-reporter` in this deployment, set with `MUSTER_AGENT` in its unit. It uses the machine's own Muster token, as every agent there does. It refuses to run as `<machine>:human`, and while `MUSTER_TASK` or `MUSTER_TOKEN` is set, so a worker can't be the reporter.
- **It passes `ci` by the rule that is there.** The step is `by = "not_author"`. The reporter never claims a task and sends no claim token, so it never joins a run's `authors`. It never uses `--force`.
- **One per project and machine,** kept by a lock file. Two on different machines do no harm ([Repeats and order](#repeats-and-order)).
- **The repository** is the project's mapped GitHub remote. `--repo` names it where there is none, or more than one.
- **When its own machine sleeps or restarts,** as a Mac may, events are missed and runs wait at `ci`. At a start, and after a wake, which shows as a jump of the wall clock against the monotonic one, it starts its streams again and sweeps everything.

### Its GitHub token

It has a fine-grained personal access token of its own, not a `gh` sign-in:

- **Only this repository,** and read-only: **Pull requests: read** and **Actions: read**. GitHub adds Metadata: read by itself. It can't push, merge, comment, set a status or approve a run.
- **It doesn't have "Checks: read",** which the user's decision named, because GitHub doesn't offer it for these tokens. Actions: read gives the same results by way of the jobs.
- **It is kept as the database passwords are:** `~/.config/muster/github.token`, mode 600, one line. The unit takes it with `LoadCredential=`, as `musterd.service` and `muster-backup.service` take theirs, and passes `--token-file` the copy in `$CREDENTIALS_DIRECTORY`. The file is read by the rule of the other [password files](security.md#surrealdb-credentials), which refuses one that others can read. launchd has no such copies, so on a Mac `--token-file` names the file itself.
- **Only `gh` gets it,** as `GH_TOKEN` in the environment of each child process, never on a command line or in a log. `gh` documents no way to read it from a file. Other processes of the same user could read that environment, and could read the file too. `GH_CONFIG_DIR` names an empty private directory, so another sign-in on the machine is never used.
- **Without `--token-file`,** as in a run by hand, `gh`'s own sign-in is used.
- **It expires.** GitHub allows 1 to 366 days, or no end. A year is a sensible choice. When it has expired, GitHub refuses every read, the reporter logs that the token was refused, and it counts as [away](#when-it-goes-wrong).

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
- **For the GitHub reporter each is the name of a GitHub Actions job,** which is also the name of its check. A commit status, another app's check, or a check that a workflow makes through the API doesn't count.
- **`audit` isn't among them.** It is the next step's work, and requiring it here would hold every run for good.
- **It is additive.** A definition without `checks` means what it means today. An older client ignores the field. An older server refuses to define it, and can't read a definition that has it, so the order of [the deploy](#deploying-it-and-going-back) matters.

### Reading GitHub

Two reads, both of which its token allows:

1. **The pull requests,** all watched ones in one GraphQL query: open or not, a draft or not, from a fork or not, `mergeable`, and the head commit. That is a point or two of the hour's 5,000.
2. **The workflow runs of the head,** for each run at `ci`: `GET /repos/{owner}/{repo}/actions/runs?head_sha=<sha>&event=pull_request`, then the jobs of each completed one that counts: `GET .../actions/runs/{id}/jobs`. Every further page is followed. For this repository that is up to three requests for each pull request.

GitHub counts the hour's limit for each user, so the reporter shares it with the owner's other tools. Five pull requests at `ci`, swept every 2 minutes with no events at all, take about 500 requests an hour.

A **workflow run counts** if its `head_repository` is this repository, its branch is the pull request's, it doesn't wait for approval (`action_required`), and it is the newest of its workflow on that head. Each required check is then in one state:

| State | When |
| --- | --- |
| **green** | its workflow run has completed and wasn't cancelled, and the job's conclusion is `success` |
| **red** | its workflow run has completed as `failure`, `timed_out` or `startup_failure`, and the job's conclusion is anything but `success`: it failed, ran out of time, was cancelled, or was skipped because a job it needs failed. In a workflow run that completed any other way but `cancelled`, a job that is `failure` or `timed_out` |
| **stopped** | its workflow run has completed, and the check is neither green nor red: the workflow run was cancelled, whatever the job says, or the job is `cancelled`, `skipped`, `neutral` or `stale` |
| **pending** | its workflow run is queued or running, or none that counts has a job of that name |

So a check whose workflow run has completed is never pending: only one that hasn't finished or hasn't appeared can wait.

- **Two workflows with a job of that name:** the worse state counts, in the order red, stopped, pending, green.
- **Attempts.** The jobs are those of the newest attempt (`filter=latest`). If a required one isn't among them and that attempt ended as `success`, its newest earlier attempt counts (`filter=all`). Whether GitHub lists the jobs that a partial re-run left alone under the new attempt wasn't checked, since this repository has no re-run yet. muster-787 records one first.
- **A check that never appears** is red once every workflow run that counts has completed and one of them is `failure`, `timed_out` or `startup_failure`, as when a workflow file is broken. Otherwise it stays pending, and `--dry-run` says that it never reported.
- **A job past its time limit** is cancelled by GitHub. Whether its workflow run then ends as `failure` or `cancelled` wasn't checked, and needn't be: the first makes it red, the second stopped.

### What it reports, and when

The run is at `ci`, and its head is the pull request's:

| What it reads | What it does |
| --- | --- |
| Every required check is green | `step pass ID ci --evidence head=<sha>`. The run goes on to `audit`, whose task is created ready |
| One or more are red | `step fail ID ci --evidence head=<sha> --reason "<sha>: check-macos failed; check, deny, links and openapi passed"`. The run goes back to `build` |
| None is red, and one has been stopped for 10 minutes | `step fail` in the same way. The reason says what GitHub shows, such as `check-macos was cancelled or timed out, and nothing has run since` or `check-macos was skipped: the pull request is a draft`. It never says that a check didn't fail |
| Anything else | nothing. The run stays at `ci`, which is what pending looks like |

**The 10 minutes** count from the later of two recorded times: when the workflow run completed, by GitHub (`updated_at`), and when the run entered this round of `ci` (`since`). A restart or `--once` doesn't start them again. The reporter wakes itself when they end, instead of waiting for the next sweep.

And around it:

| Case | What happens |
| --- | --- |
| **A new head** | The run is at `ci` or past it, and the pull request's head isn't the run's. Once two reads 30 seconds apart agree, it reports `step head ID --head <sha>`, with no claim token. A run past `ci` goes back there and its audit is void. Two reads, because GitHub may briefly answer with an older head, and Muster takes any head it hasn't seen. The wait also lets an auditor that pushed report the head first, as its author. A new head at `ci` itself sends no `step` notice, so another reporter learns of it from its next read of the run |
| **A head the run has seen before** (a branch reset to an old commit) | Muster refuses it without `--force`. The reporter logs it and leaves it to a person |
| **The head moves between the read and the report** | A pass for the old head is true of the old head. The next read reports the new one, which voids it. If somebody reported the new head first, Muster refuses the pass as stale |
| **A draft** | `check-macos` is skipped, so it is stopped, and after 10 minutes at `ci` the run goes back with that reason. `gh pr ready` before that starts the real run |
| **A merge conflict** | GitHub starts no `pull_request` workflow while there is one, so a head pushed with a conflict never gets checks. When `mergeable` is `CONFLICTING` and no workflow run counts for the head, the reporter logs it and `--dry-run` shows it. The run waits. Whether it should go back instead is [decision 8](#decisions-for-the-user) |
| **A re-run while the run is at `ci`** | The workflow run is going again, so its checks are pending until it completes |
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

- **A stream for each pull request whose run is at `ci`,** at most four at once, those that came to `ci` first: one child process, `gh event listen --resource <url> --event <types> --follow`, for `check_suite.status.changed`, `head.changed` and `state.changed`.
- **Whatever it prints is a wake-up,** on either output. When `gh` attaches or attaches again it says so on standard error, so the state is read after every attach without parsing that text. Wake-ups within 2 seconds share one read.
- **The sweep** reads the live runs and then every watched pull request, whatever the events say: every 10 minutes, and every 2 minutes for one with no stream. It finds missed events, and does the whole job if the preview is off for the account.
- **When a child exits** it is started again after 1 minute, then 2, 4, 8 and 15. A refused subscription (GitHub's limit, no access to the preview, or a `gh` older than 2.105.0, which has no `gh event`) is logged once for each pull request, not at each try.
- **Four, because the server's host is short of memory,** at 27 MiB each. The unit has `MemoryMax=192M`. A run past `ci` needs only its head read, so the sweep is enough for it.
- **Subscriptions are cleaned up.** When a run leaves `ci`, the reporter stops that child, by its pid, and deletes the subscription, which it finds by its resource and its three event types. Another agent's `gh event listen` for other types on that pull request has a subscription of its own and isn't touched. Two reporters under one GitHub account may share theirs, and a deletion then ends the other's stream too: if it still watches, it subscribes again when it restarts the child. At a normal stop it leaves them: the next start gets the same ones back.

One process that reads GitHub every few minutes replaces every agent that polled.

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

### While the Mac sleeps

The reporter and `musterd` are on the server's host, so nothing waits for the Mac. The result is recorded, the run moves, and the notices are written. What a sleeping Mac's agents see:

- **Their notices wait in their inboxes,** for up to 30 days. The push to the Mac fails and is [tried again](notices.md#push-adapters), four more times over about 22 hours, or as soon as another push gets through. An agent's next `muster inbox` shows them in any case.
- **A worker on the Mac may lose its lease,** since nothing renews it. If CI fails then, nobody holds the task, so it is `ready` instead of `sent_back`, and an agent on another machine can take it.
- **After a green result** the audit task is ready at once, and an auditor on another machine can start.

## When it goes wrong

| Failure | What happens to runs | Where it shows |
| --- | --- | --- |
| The reporter is stopped | They wait at `ci` | `muster doctor`'s new check, `reporters`, and so a `health` notice; the UI's horizon, after 4 hours at one step |
| The server's host is down | Nothing moves, since `musterd` is down with it. The reporter sweeps everything at its start | [The watchdog](operations.md#the-watchdog), on another machine |
| The token expired or was revoked, GitHub is down, or the rate limit is spent | They wait. It tries again, and waits as long as GitHub asks | Its log, which says which of these it is, and `reporters` once it has read nothing for 15 minutes |
| The token file is missing | The unit doesn't start (`243/CREDENTIALS`), and systemd tries again | `reporters`, and `systemctl --user status muster-report-github` |
| The preview is off, or the subscription limit is reached | They move up to 2 minutes later | Its log |
| `musterd` is down | It tries again. Nothing is queued: the next read says it all | [The watchdog](operations.md#the-watchdog) |
| A required name is wrong, or its workflow was removed | They wait, since a check that never reports is pending | `--dry-run` names it as never reported; the horizon |
| The pull request has a merge conflict, so no checks start | They wait | Its log, `--dry-run`, and the horizon |
| `musterd` is rolled back to a version that doesn't know `checks` | Those that follow the new definition can't move | [Deploying it, and going back](#deploying-it-and-going-back) |
| The orchestrator reports by hand meanwhile | Its report counts, and the reporter's repeat changes nothing | The evidence's *reported by* |
| The reporter is wrong | A run moves too early, or goes back | The evidence names `<machine>:ci-reporter`, in the UI and the events. GitHub's ruleset still blocks the merge |

- **The `reporters` check** is opt-in: `[health] reporters = ["pc:ci-reporter"]` in `musterd.toml`. It warns when a run has waited over 15 minutes at a step that names `checks` and no listed agent was seen in that time. With no run waiting it is quiet, so a reporter on a Mac that sleeps overnight warns nobody.
- **Being seen means working.** Every request but a [passive](cli-and-api.md#the-http-api) `GET` refreshes an agent's `last_seen`, and a write can't be passive. So the reporter has two modes:
  - **Working:** its last good read of GitHub is under 15 minutes old. Its requests are ordinary, and it moves its inbox's read position on (`POST /v1/inbox/read`) after each batch. Otherwise the long poll would answer at once with the same notices, and the unread-inboxes check would warn.
  - **Away:** 15 minutes have passed without a good read, or it has just started and has had none. Then **every** request is a passive `GET`: the runs, the tasks and the inbox, which it polls with `after=` to keep its place without a write. It subscribes, moves the read position and reports only after the next good read. So neither a notice that arrives meanwhile nor launchd restarting it over and over makes it look alive.
- **Its log** is JSON lines on standard error: each wake-up, verdict, report and refusal, with the task, the pull request and the head. Under systemd that is `journalctl --user -u muster-report-github`, and under launchd `~/Library/Logs/muster-report-github.log`.

## Phase 2: the webhook, a sketch

This part isn't ready to build. It says what phase 2 is for, its shape, and what a full design must settle. muster-788 starts with that design, if the user wants the webhook at all ([decision 6](#decisions-for-the-user)).

A webhook needs no GitHub credentials, only a secret to verify each delivery's signature. Its cost is that something must be reachable from the internet. It used to buy one thing, results while the machine with `gh` sleeps, and phase 1 has that now that the reporter runs on the server's host. What is left is small: no GitHub token on that host, and no need for the preview.

**The shape.** GitHub posts to a public address, such as Tailscale Funnel's, which passes the request to `muster-hook` on the server's host. That is a small process of its own, which holds the webhook's secret and neither a machine token nor GitHub credentials. It checks the signature of the raw body before it parses anything, and writes normalised facts to a spool. `muster report github` reads the spool as a second source and reports as in phase 1. `musterd` isn't involved.

**What phase 1 must keep possible:**

- **Judging is a pure function of a snapshot:** a pull request's state and head, and the newest run of each workflow with its jobs. It knows neither `gh` nor GraphQL. This is the forge-neutral interface, and `gh` is its first source.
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
- **A fork's run on the same commit.** Somebody may push one of our commits to a fork, on a branch of the same name, and open a pull request. GitHub then lists that workflow run for the same commit, and its branch looks like ours. Each one names the repository that its head came from (`head_repository`), and the reporter counts only those from this one.
- **Approval stands before all of it.** Every outside contributor's run waits for the owner. One that waits has the conclusion `action_required`, and it is never counted, so it can't hide the real run either.

**What stays as it is.** A branch in this repository runs its own `ci.yml`, so its author can make a check pass that shouldn't. No reader of GitHub's results can see that. The auditor reads every change to `.github/` for this reason ([CI](development/pull-requests.md#ci)). Muster's `ci` evidence says what GitHub showed, and no more.

**What the reporter can be made to do.** It runs `gh` with fixed arguments and a number and a repository that were checked, never through a shell. It takes no text from GitHub into a report, a notice or a command. It only reads, apart from its own event subscriptions.

**What its token is worth.** Whoever takes it can read this repository's pull requests and Actions, which are public anyway, spend the owner's rate limit, and end the owner's event subscriptions. It can write nothing, so it can't change what GitHub shows. Any process of the same user on that host can read it, as it can the other credentials there ([What your own processes can do](security.md#what-your-own-processes-can-do)). That is why it is this narrow token and not a full sign-in, which could push and merge. If it leaks, revoke it on GitHub, make another and restart the unit.

**The webhook's secret,** if phase 2 is built: whoever has it can forge deliveries, and so move a run past `ci` or back. They can't pass an audit, answer a decision or merge.

## Testing

No test talks to GitHub or to the live server.

| Piece | How |
| --- | --- |
| Judging a snapshot | A pure function, with a case for each row of the tables above. The snapshots are recorded from this repository and cut to the fields used: green, a draft's skipped run beside a real one, a cancelled run with `check-macos` failed, a queued run without it. Made by hand: a cancelled check in a failed suite, in a cancelled one and in a successful one; a check skipped because a job it needs failed; a broken workflow file; a conflict with no workflow runs; a run from a fork on the same commit. One recorded from a real re-run of failed jobs. One test goes through every pair of a workflow run's and a job's conclusion, and none in a completed workflow run is pending |
| Order and repeats | A property test with a fixed seed: any order and repetition of wake-ups ends in the same report, and a re-run and a new round between any two reads never fail that round on the old result. Two planted mistakes make it fail: a missing check counted as green, and the second read of the run left out |
| The reporter | A stand-in `gh`, written with `muster_testkit::script::write_executable`, that answers from files and prints events when told to. Muster is `Rig::surreal()` of the CLI's contract tests (`crates/muster/tests/contract/rig.rs`): the real router over the real store, on a throwaway SurrealDB. `MemStore` keeps no procedures, so it can't serve here. CI sets `MUSTER_REQUIRE_SURREAL=1`, so these tests can't be skipped there. They cover a pass, a failure, a new head, a head that moves mid-report, an exit of `gh`, a refused subscription, a sleep and the 10 minutes (an injected clock), and a second reporter |
| The token | On the same rig: `gh` gets it in its environment and in no argument; the log and the errors never hold it, a refused token (401) included; a token file that others can read is refused |
| Being away | On the same rig: with `gh` failing, the reporter starts, gets notices and polls, and its `last_seen` doesn't move. After a good read it does |
| The gates | `decide_step`'s tests already cover repeats, stale heads and authors. New ones cover the form of `checks` and the holder's `step` notice |
| The unit and the installer | The installer's `--dry-run` and its steps against stand-ins, as [the watchdog's](operations.md#the-watchdog) are tested. `systemd-analyze verify` on the unit |
| By hand, at the install | `muster report github --once --dry-run` with the real token, which writes nothing |

## Building it

### muster-787: the reporter

Four pull requests, in this order. The second and third can be built side by side.

1. **Contract** (`contract`): `checks` on a step, in `muster-core`'s `procedure/definition.rs`, `muster-api`'s `StepBody` and `StepView`, `openapi.yaml`, and the contract tests and goldens; and the doctor check's name, `DoctorCheck::Reporters` in `muster-api/src/response.rs`, with its schema and its wire-name test. An export and an import carry `checks`. No migration, since a definition is a flexible object.
2. **Server** (`lane: server`): the holder's `step` notice (`muster-core/src/run_notice.rs`, `musterd/src/notifier.rs`), and what the `reporters` check does: `[health] reporters` in the configuration, and `musterd/src/doctor.rs`. Updates [Notices](notices.md) and [Operations](operations.md).
3. **The command** (`lane: cli`): `crates/muster/src/commands/report.rs`, with `report/judge.rs` (pure), `report/github.rs` (the two reads and the token) and `report/streams.rs` (the children). The CLI stays synchronous: a thread for each child and one for the inbox, into one channel. Updates [CLI and API](cli-and-api.md).
4. **This deployment** (`lane: ops`): `deploy/systemd/muster-report-github.service`, `install-pc.sh --reporter`, and the LaunchAgent with `install-local-mac.sh --reporter`; `cargo xtask deploy` restarting the reporter where it runs, so that it isn't left on the old binary; `checks` in `procedures/pr.toml`; `rex-agent` leaving a green `step` in the worker's inbox ([how](#who-is-told)); [Operations](operations.md) with [the install](#installing-it) and the token's renewal, [Security](security.md) with the token, and the [quick start on macOS](quickstart-macos.md); and AGENTS.md, both skills, [Procedures](procedures.md) and [Pull requests](development/pull-requests.md), which then say that the reporter reports CI and the orchestrator does it by hand only when the reporter is away.

#### Installing it

On the server's host, as the user that runs `musterd`, with no `sudo`. It is a step the user takes, when they choose to:

1. **Make the token** on GitHub, under Settings > Developer settings > Fine-grained tokens: the owner's account, only this repository, Pull requests: read and Actions: read, a year.
2. **Run the installer.** `--dry-run` prints each change and makes none:

   ```sh
   bash deploy/install-pc.sh --reporter --dry-run
   bash deploy/install-pc.sh --reporter
   ```

   It does this, and running it again changes only what is missing or old:
   1. checks that `muster status` works and that `gh` is there, and says so if it is older than 2.105.0, since then there are only sweeps;
   2. asks for the token on the terminal, without showing it, and writes `~/.config/muster/github.token` with mode 600. It never takes it as an argument, and keeps a file that is there;
   3. runs `muster report github --once --dry-run` with it, and stops if GitHub refuses the token;
   4. installs the unit in `~/.config/systemd/user`, enables it and starts it. The user lingers already, for `musterd`.
3. **Add** `reporters = ["pc:ci-reporter"]` to `[health]` in `musterd.toml`, and restart `musterd`.

**The unit** is hardened as `musterd.service` is: `NoNewPrivileges=yes`, `ProtectSystem=strict`, `ProtectHome=read-only`, `PrivateTmp=yes`, with a `StateDirectory=` for its lock and `gh`'s empty configuration. It has `Restart=always`, with 30 seconds between tries, and comes after `musterd.service` without needing it, so a deploy that stops `musterd` doesn't stop the reporter.

**A new token,** before the old one expires: write it to the file and `systemctl --user restart muster-report-github`, since systemd copies the credential at each start.

**`--reporter --uninstall`** stops the unit and removes it and the token file. The token itself is revoked on GitHub.

**On a Mac that runs `musterd`:** `bash deploy/install-local-mac.sh --reporter` does the same with a LaunchAgent, `dev.muster.report-github`.

#### Deploying it, and going back

1. Deploy `musterd` and the CLI with slices 1 to 3.
2. Define `pr` again, with `checks`. New runs follow it, and live runs keep their version.
3. [Install the reporter](#installing-it), and subscribe the orchestrator to `step`.

**After step 2, `musterd` can't simply go back to a binary from before slice 1.** That one refuses fields it doesn't know when it reads a definition from the store too, not only when one is defined. So every run that follows the new version stops there: its steps can't be passed, failed or gated. A definition can't be deleted. So let the new server run for a few days before step 2, and roll back after it only to a binary that has slice 1. If an older one is unavoidable, first detach the runs of the new version (`muster procedure detach`) and close their tasks by hand. Even then the older `musterd admin verify`, which reads every definition, fails, and with it the hourly restore test, until the newer binary is back. Before step 2 a rollback needs nothing. After step 3, take `reporters` out of `musterd.toml` before going back to a binary from before slice 2, which refuses to start on a setting it doesn't know.

### muster-788: the webhook

Only if the user wants it ([decision 6](#decisions-for-the-user)), after muster-787 has run for a few weeks. Its first pull request is the full design, which answers [the eight points above](#phase-2-the-webhook-a-sketch) from recorded deliveries. The slices follow from it: the second source in the reporter, the listener in a crate of its own, then the unit, the runbook, and the changes to [Security](security.md) and [Topology](topology.md). The user types the `sudo` steps, changes the tailnet's policy and creates the webhook.

## Decisions for the user

The second is decided. The others are open.

1. **Where are the required checks named?** Recommended: in the procedure's definition (`checks`), so a run pins them. The other choice is to read GitHub's ruleset, which leaves nothing to keep in step but can't show a check that hasn't reported.
2. **Where does the reporter run?** **Decided on 2026-12-29:** on the server's host, the PC in this deployment, which is always on, with a [read-only token](#its-github-token) for this repository and not a full `gh` sign-in. The design had recommended the Mac.
3. **Is a preview feature acceptable?** Recommended: yes, because the sweep does the same job up to 2 minutes later if GitHub withdraws it.
4. **When is a failure reported?** Recommended: when its workflow has finished. The worker then hears every failure of that workflow at once, and a re-run is never mistaken for a failure. Reporting the first red job would save up to 25 minutes on Linux, at the risk of a second push for the second failure.
5. **What happens when a required check was cancelled or skipped, and nothing runs again?** That covers a job that ran out of time and a pull request still a draft. Recommended: after 10 minutes the run goes back, with a reason that says so. The other choice is to leave the run waiting at `ci`, where only the horizon shows it.
6. **Is the webhook built at all?** Recommended: no, unless the reporter falls short in use. Its main reason was a sleeping Mac, and decision 2 took that away. Phase 2 is only a sketch until then, and its full design would come to the user first.
7. **Is the holder told of a green result?** Recommended: yes, in its inbox, without waking the worker. The other choice is to tell it only of failures, as today, and leave `musterd`'s notices unchanged.
8. **Does a merge conflict send the run back?** Recommended: yes, after the same 10 minutes, with a reason that says to merge `main`: no checks will start until somebody does, and that is the holder's work. Until this is answered, the design only logs and shows it.
