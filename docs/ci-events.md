# CI results as events

**Status: phases 1 and 1b are built.** Phase 1 runs here. Of phase 1b, the reporter's part is off until the user [turns it on](operations.md#peoples-comments). Phase 1 is a step's `checks`, the holder's `step` notice for a check that passed, the `reporters` check, [`muster report github`](cli-and-api.md#muster-report-github), and [its installer](operations.md#the-ci-reporter). This repository's own procedure names its `checks`. The user [deploys and installs it](#deploying-it-and-going-back). Phase 1b is [the notes](#what-is-written-in-muster), [`rex-agent comment`](#how-our-agents-post), which the user [sets up](operations.md#how-agents-post-on-github), and the reporter's `--comments-since` ([ADR 0012](decisions/0012-ci-results-as-events.md), proposed on 2026-12-29). The user approved phase 1 that day, added phase 1b, and decided not to build phase 2 now. Phase 2 is a sketch. [No decision is open](#decisions-for-the-user). Until the reporter runs, and whenever it is away, the orchestrator reports CI by hand, as [the PR lifecycle](procedures.md#the-pr-lifecycle) says.

When a pull request's required checks are all green, or one has failed, its [procedure run](procedures.md) should move by itself, and the agents concerned should get a notice. Nobody should have to poll GitHub.

- **Phase 1, `muster report github`:** a client that waits for GitHub's events, reads the pull request, and reports evidence to its run.
- **[Phase 1b](#phase-1b-comments-from-people), comments:** the same reporter brings what people write on the pull request to the agent that works on it.
- **Phase 2, `muster-hook`:** an optional process that receives GitHub's webhooks and feeds the same reporter. Only [a sketch](#phase-2-the-webhook-a-sketch), and not built unless the reporter falls short.

`musterd` talks to GitHub in none of them.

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

`muster report github [--project P] [--repo OWNER/NAME] [--token-file FILE] [--comments-since TIME] [--agent-login LOGIN]... [--once] [--dry-run] [--json]`

`--comments-since` and `--agent-login` are [phase 1b](#phase-1b-comments-from-people)'s.

It runs until it is stopped. `--once` makes one pass and exits; if it finds a new head or a conflict, it waits the 30 seconds for [the second read](#what-it-reports-and-when). `--dry-run` makes one pass too, reports nothing and doesn't wait. Each of them prints each watched run with its pull request, its head, whether it has a merge conflict, each required check's state and what would be reported. If GitHub won't show one of the pull requests, they still do the others, and then [fail with its name](cli-and-api.md#muster-report-github).

### Where it runs, and as whom

- **On the server's host, beside `musterd`** (decided by the user on 2026-12-29). That machine is always on, so a result is recorded when it arrives. It is a user unit of its own, `muster-report-github.service`, installed only if asked for ([Installing it](#installing-it)). Stopping one doesn't stop the other, and `musterd` still never talks to GitHub.
- **On a Mac that runs `musterd`** ([Quick start on macOS](quickstart-macos.md)) it is a LaunchAgent with `KeepAlive`, beside `musterd`'s. In fact any machine that reaches `musterd` can run it.
- **It isn't started with `muster run`,** which holds a task's claim for a command. The reporter holds no task.
- **It has a name of its own,** `<machine>:ci-reporter`, so `pc:ci-reporter` in this deployment, set with `MUSTER_AGENT` in its unit. It uses the machine's own Muster token, as every agent there does. It refuses to run as `<machine>:human`, and while `MUSTER_TASK` or `MUSTER_TOKEN` is set, so a worker can't be the reporter.
- **It passes `ci` by the rule that is there.** The step is `by = "not_author"`. The reporter never claims a task and sends no claim token, so it never joins a run's `authors`. It never uses `--force`.
- **It never uses [the connection helper](cli-and-api.md#the-connection-helper),** whatever `config.toml` or `MUSTER_HELPER` says, and never starts one. On the server's host every request is direct already. On another machine the reporter runs for long enough to keep its own connection open. A helper that it started would count against its unit's memory limit and end with the unit, while other commands used it.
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

A run at `build` isn't watched, except for [comments](#finding-them): its worker may still push, and passing `build` names the head. An open pull request with no run isn't either, since there is nowhere to put its evidence. A task that should be told of CI follows a procedure.

Muster tells the reporter when this set changes. It subscribes to its project's `step` notices and long-polls its own inbox (`GET /v1/inbox?wait=60`). After subscribing, it reads the live runs again to catch changes made before notices could reach it. Muster tells nobody when a subscription is removed, lapses or is lost in a restore, and the inbox then only stays empty. So once a minute the reporter asks for its subscriptions (`GET /v1/subscriptions`). If none brings the project's `step` notices any more, it subscribes and reads the live runs again. After a refusal it tries again after 30 seconds, then 1, 2, 4 and 5 minutes, whatever wakes it meanwhile. An answer that doesn't come isn't taken for a loss, and has the same pauses. After a notice, and at every [sweep](#events-and-the-sweep), it reads the live runs (`GET /v1/runs`) and each one's task, so a missed notice costs at most one sweep. Definitions never change, so it keeps those it has read.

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

- **For `musterd` they are opaque names.** It checks their form when the procedure is defined: only on a `check` step, 1 to 32 names, each of 1 to 200 characters, not blank, with no control characters, none twice. It stores them and shows them. It doesn't say who reported each one.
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
| **red** | its workflow run has completed as `failure`, `timed_out` or `startup_failure`, and the job has a conclusion other than `success`: it failed, ran out of time, was cancelled, or was skipped because a job it needs failed. In a workflow run that completed any other way but `cancelled`, a job that is `failure` or `timed_out` |
| **stopped** | its workflow run has completed, and the check is neither green nor red: the workflow run was cancelled, whatever the job says, or the job is `cancelled`, `skipped`, `neutral` or `stale`. Also if none has a job of that name, all that count have completed, none failed and one was cancelled |
| **pending** | its workflow run is queued or running, none that counts has a job of that name, or the job has no conclusion yet |

So a check whose workflow run has completed doesn't stay pending: only one that hasn't finished or hasn't appeared can wait.

- **A re-run may start between the two reads.** The workflow run then says completed, and its jobs are already those of the next attempt. So the reporter compares `run_attempt`: if a job's is higher than the workflow run's, or a job has no conclusion, the check is pending and both are read again.
- **Two workflows with a job of that name:** the worse state counts, in the order red, stopped, pending, green. A workflow run that hasn't completed doesn't list all its jobs yet, so it may be the second one without showing it. The step therefore passes only once every workflow run that counts has completed. The price is that a slow workflow with no required check delays the pass. One case is left: if the second workflow was cancelled, or failed to start, before GitHub made its job, nothing shows that the job was coming, and the step passes on the first one's green.
- **Attempts.** The jobs are those of the newest attempt (`filter=latest`). If a required one isn't among them and that attempt ended as `success`, its newest earlier attempt counts (`filter=all`). If that attempt failed, the check is red, and the reason says only what is known: `check has no result in attempt 2, which failed`. It never says that the check itself failed, since it may have passed in an attempt before. A partial re-run recorded on 2026-12-29 listed the jobs it left alone again under the new attempt, with their old times and results. A job that waits for others, as `check-macos` does, was missing until they had finished. So this rule is for a case that wasn't seen, and is tested on one made by hand.
- **A check that never appears** is red once every workflow run that counts has completed and one of them is `failure`, `timed_out` or `startup_failure`, as when a workflow file is broken. If none failed and one was cancelled, it may have been cancelled before it made the check's job: the check is stopped, since when the last of the cancelled ones completed. Otherwise it stays pending, and `--dry-run` says that it never reported.
- **A job past its time limit** is cancelled by GitHub. Whether its workflow run then ends as `failure` or `cancelled` wasn't checked, and needn't be: the first makes it red, the second stopped.

### What it reports, and when

The run is at `ci`, and its head is the pull request's:

| What it reads | What it does |
| --- | --- |
| Every required check is green, and every workflow run that counts has completed | `step pass ID ci --evidence head=<sha>`. The run goes on to `audit`, whose task is created ready |
| One or more are red | `step fail ID ci --evidence head=<sha> --reason "<sha>: check-macos failed; check, deny, links and openapi passed"`. The run goes back to `build` |
| None is red, and one has been stopped for 10 minutes | `step fail` in the same way. The reason says what GitHub shows, such as `check-macos was cancelled or timed out, and nothing has run since` or `check-macos was skipped: the pull request is a draft`. It never says that a check didn't fail |
| No workflow run counts for the head, 10 minutes have passed, and two reads 30 seconds apart both say that `mergeable` is `CONFLICTING` | `step fail`, with the reason `merge conflict with the base branch: GitHub starts no checks until it is merged in` |
| Anything else | nothing. The run stays at `ci`, which is what pending looks like |

**The 10 minutes** count from the later of two recorded times: when the workflow run completed, by GitHub (`updated_at`), and when the run entered this round of `ci` (`since`). With a conflict there is no workflow run, and they count from the later of `since` and the head's arrival: the time of the `step_reported` event in the task's history, because a new head at `ci` doesn't start a new round. A restart or `--once` doesn't start them again. The reporter wakes itself when they end, instead of waiting for the next sweep.

And around it:

| Case | What happens |
| --- | --- |
| **A new head** | The run is at `ci` or past it, and the pull request's head isn't the run's. Once two reads 30 seconds apart agree, it reports `step head ID --head <sha>`, with no claim token. A run past `ci` goes back there and its audit is void. Two reads, because GitHub may briefly answer with an older head, and Muster takes any head it hasn't seen. The wait also lets an auditor that pushed report the head first, as its author. A new head at `ci` itself sends no `step` notice, so another reporter learns of it from its next read of the run |
| **A head the run has seen before** (a branch reset to an old commit) | Muster refuses it without `--force`. The reporter logs it and leaves it to a person |
| **The head moves between the read and the report** | A pass for the old head is true of the old head. The next read reports the new one, which voids it. If somebody reported the new head first, Muster refuses the pass as stale |
| **A draft** | `check-macos` is skipped, so it is stopped, and after 10 minutes at `ci` the run goes back with that reason. `gh pr ready` before that starts the real run |
| **A merge conflict** | GitHub starts no `pull_request` workflow while there is one, so a head pushed with a conflict never gets checks. After 10 minutes at `ci` the run goes back, so that the holder merges the base branch in. A conflict that appears after the checks started changes nothing here, since they are judged as usual |
| **A re-run while the run is at `ci`** | The workflow run is going again, so its checks are pending until it completes |
| **A re-run after a failure** | The run is at `build`, so nothing is reported. The holder re-runs the checks and passes `build` again with the same head, and the reporter judges it afresh. If it passes `build` with nothing re-run, the step fails again at once, which is right |
| **A step whose failure gives nobody work** | Its `on_fail` isn't a `work` step but, say, an earlier `check` step, which may pass again at once on the same results. So that the run doesn't go round and round, the reporter never fails such a step twice on the same head and workflow runs (attempts and conclusions included), nor twice on a merge conflict that keeps the same head's checks from starting. The run stays at the step, where the UI's horizon shows it after 4 hours. Other results or another head count at once. It keeps this in memory, so a restart may add one round |
| **A check goes red after `ci` passed** | Nothing in Muster changes. GitHub's ruleset blocks the merge, and [the merge rule](development/pull-requests.md#the-merge-rule) looks at GitHub first |
| **The pull request is closed or merged** | Nothing is reported, and it has no stream. The 10-minute sweep still looks, so one that is opened again is found. The merge is `tools/merge-pr`'s to record |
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
3. read again the workflow runs that were judged, and the run. If a workflow run has another attempt or status, or the run another step, round or head, throw the judgement away and start over.

What is judged was then read after the round began, whatever the two machines' clocks say. A refusal for the wrong step or a stale head is an ordinary outcome: it logs it and reads again at the next wake.

### Events and the sweep

- **A stream for each pull request whose run is at `ci`,** at most four at once, those that came to `ci` first: one child process, `gh event listen --resource <url> --event <types> --follow`, for `check_suite.status.changed`, `head.changed` and `state.changed`.
- **Whatever it prints is a wake-up,** on either output. When `gh` attaches or attaches again it says so on standard error, so the state is read after every attach without parsing that text. Wake-ups within 2 seconds share one read.
- **The sweep** reads the live runs and then every watched pull request, whatever the events say: every 10 minutes, and every 2 minutes for one with no stream. It finds missed events, and does the whole job if the preview is off for the account.
- **When a child exits** it is started again after 1 minute, then 2, 4, 8 and 15. A refused subscription (GitHub's limit, no access to the preview, or a `gh` older than 2.105.0, which has no `gh event`) is logged once for each pull request, not at each try.
- **Four, because the server's host is short of memory,** at 27 MiB each. The unit has `MemoryMax=192M`. A run past `ci` needs only its head read, so the sweep is enough for it.
- **Subscriptions are cleaned up.** When a run leaves `ci`, the reporter stops that child, by its pid, and deletes the subscription, which it finds by its resource and its event types. Another agent's `gh event listen` for other types on that pull request has a subscription of its own and isn't touched. Two reporters under one GitHub account may share theirs, and a deletion then ends the other's stream too: if it still watches, it subscribes again when it restarts the child. At a normal stop it leaves them: the next start gets the same ones back.

One process that reads GitHub every few minutes replaces every agent that polled.

## Who is told

| What happened | The orchestrator, subscribed to `step` and `ready` | The holder |
| --- | --- | --- |
| All green | `step`: `muster-118 pr: ci → audit (head 3f2a1c9)`, and `ready` for the new audit task | `step`, the same line |
| Failed, stopped, or held up by a conflict | `step`, with the reason. Also `ready`, if nobody holds the task | `sent_back`, with the reason |
| A new head after `ci` | `step` | Nothing for the task's holder. The auditor whose round is void gets `sent_back` |

- **No new notice kind.** The one new rule is for the green case, and is built: when a run passes a `check` step, its holder is sent the `step` notice without subscribing. Before, the holder heard only of failures. It is in `muster_core::run_notice`.
- **An idle worker needn't be woken by good news.** While its pull request goes on to the audit it has nothing to do, and a turn it ends sends the orchestrator a needless report. So `rex-agent` leaves a green `step` in the worker's inbox, where the next prompt's hook, or a Codex worker's watcher, finds it. `sent_back` is pushed as today.
  - **How it knows one.** A pushed `rex` line carries no kind, only `[muster #1843] muster-118 pr: ci → audit (head 3f2a1c9)`. `rex-agent` already knows lease notices by their wording, and does the same here: the line names the task of the worker's own live claim and has the form `<procedure>: <step> → <step>`, without `failed` or `reset`. A test on each side pins the wording. A line it doesn't recognise is delivered, which costs a turn and loses nothing.
  - **Its limit: a check that leads to a `work` step.** There the holder does have work to do, and `rex-agent` keeps the pass quiet all the same, since the line doesn't say what kind the next step is. The holder finds it at its next prompt, and nothing else tells it. `pr` has no such step. In a procedure that has one, the orchestrator, which gets the same notice, tells the worker.
  - **It isn't recorded as delivered.** The inbox leaves out numbers in `rex-agent`'s log of delivered notices, so a green `step` is kept out of that log, and only noted in the worker's run log.
  - **`rex-agent` comes first.** One without this rule wakes the worker at each green result, once `musterd` sends the notice. So the new `rex-agent` is installed where workers run [before `musterd` is deployed](#deploying-it-and-going-back).
- **The orchestrator subscribes once:** `muster watch --notice step`, beside the kinds it wants kept.

### While the Mac sleeps

The reporter and `musterd` are on the server's host, so nothing waits for the Mac. The result is recorded, the run moves, and the notices are written. What a sleeping Mac's agents see:

- **Their notices wait in their inboxes,** for up to 30 days. The push to the Mac fails and is [tried again](notices.md#push-adapters), four more times over about 22 hours, or as soon as another push gets through. An agent's next `muster inbox` shows them in any case.
- **A worker on the Mac may lose its lease,** since nothing renews it. If CI fails then, nobody holds the task, so it is `ready` instead of `sent_back`, and an agent on another machine can take it.
- **After a green result** the audit task is ready at once, and an auditor on another machine can start.

## When it goes wrong

| Failure | What happens to runs | Where it shows |
| --- | --- | --- |
| The reporter is stopped | They wait at `ci` | `muster doctor`'s `reporters` check, and so a `health` notice; the UI's horizon, after 4 hours at one step |
| The server's host is down | Nothing moves, since `musterd` is down with it. The reporter sweeps everything at its start | [The watchdog](operations.md#the-watchdog), on another machine |
| The token expired or was revoked, GitHub is down, or the rate limit is spent | They wait. It tries again, and waits as long as GitHub asks, but an hour at most, which is how often GitHub renews its limits | Its log, which says which of these it is, and `reporters` once it has read nothing for 15 minutes |
| GitHub refuses to show the workflow runs or jobs of one pull request, or shows something that can't be read | That run waits, and is tried again after 30 seconds, then later each time, up to 5 minutes. The others go on | Its log, with the pull request. If no run that waits for checks can be read, it may be the token, so that isn't a good read, and `reporters` warns after 15 minutes |
| The token file is missing | The unit doesn't start (`243/CREDENTIALS`), and systemd tries again | `reporters`, and `systemctl --user status muster-report-github` |
| The preview is off, or the subscription limit is reached | They move up to 2 minutes later | Its log |
| The reporter's subscription is removed from Muster | They move. A change of a run made meanwhile is read once the reporter has subscribed again, which it tries within a minute, or within 5 if Muster didn't answer it or refused, and at the latest at the next [sweep](#events-and-the-sweep) | Its log: `subscription_lost` |
| `musterd` is down | It tries again. Nothing is queued: the next read says it all | [The watchdog](operations.md#the-watchdog) |
| A required name is wrong, or its workflow was removed | They wait, since a check that never reports is pending. If a workflow run was cancelled, they go back after 10 minutes | `--dry-run` names it as never reported; the horizon |
| The pull request has a merge conflict, so no checks start | They go back after 10 minutes, with that reason | The holder's `sent_back`, or `ready` |
| GitHub doesn't say what an author may do | The comment waits for the next read | Its log, once: `comment_waits` |
| `musterd` is rolled back to a version that doesn't know `checks` | Those that follow the new definition can't move | [Deploying it, and going back](#deploying-it-and-going-back) |
| The orchestrator reports by hand meanwhile | Its report counts, and the reporter's repeat changes nothing | The evidence's *reported by* |
| The reporter is wrong | A run moves too early, or goes back | The evidence names `<machine>:ci-reporter`, in the UI and the events. GitHub's ruleset still blocks the merge |

- **The `reporters` check** (built, [Operations](operations.md#health-and-observability)) is opt-in: `[health] reporters = ["pc:ci-reporter"]` in `musterd.toml`. It warns when a run has waited over 15 minutes at a step that names `checks` and no listed agent was seen in that time. With no run waiting it is quiet, so a reporter on a Mac that sleeps overnight warns nobody.
- **Being seen means working.** Every request but a [passive](cli-and-api.md#the-http-api) `GET` refreshes an agent's `last_seen`, and a write can't be passive. So the reporter has two modes:
  - **Working:** its last good read of GitHub is under 15 minutes old. Its requests are ordinary, and it moves its inbox's read position on (`POST /v1/inbox/read`) after each batch. Otherwise the long poll would answer at once with the same notices, and the unread-inboxes check would warn.
  - **Away:** 15 minutes have passed without a good read, or it has just started and has had none. Then **every** request is a passive `GET`: the runs, the tasks and the inbox, which it polls with `after=` to keep its place without a write. It subscribes, looks after its subscription, moves the read position and reports only after the next good read. So neither a notice that arrives meanwhile nor launchd restarting it over and over makes it look alive.
- **Its log** is JSON lines on standard error: each wake-up, verdict, report and refusal, with the task, the pull request and the head. Under systemd that is `journalctl --user -u muster-report-github`, and under launchd `~/Library/Logs/muster-report-github.log`.

## Phase 1b: comments from people

The user asked for this on 2026-12-29: what a person writes on a pull request should reach the agent that works on it. The same reporter does it, with the same unit, token and re-reads. It comes after the four slices of phase 1, which don't need it.

- **Somebody who can write to the repository:** the comment becomes a note on the pull request's task. The holder gets `note_added` and acts on it.
- **Anybody else:** the comment is recorded as untrusted. Its text is withheld from agents, and only the orchestrator is told.
- **Our own agents:** skipped.

It is off unless the unit passes `--comments-since TIME`, and the installer writes the time at which it was turned on. A comment that was neither written nor edited since then is never relayed. Before that time, agents [posted as the owner](#our-own-agents-comments).

### What GitHub says about comments

Checked on 2026-12-29, in the same pages, in GitHub's GraphQL schema and in this repository:

| Finding | What it means here |
| --- | --- |
| "Comments on the pull request's conversation tab don't produce events yet" | Ordinary comments are found by the regular read, never by an event |
| `review.submitted` comes for a submitted review. "Each single review comment, and each reply to a review comment, also counts as a review" | A review can wake the reporter, and the review is what it reads |
| No event says that a comment was edited or deleted | The regular read finds that too |
| GitHub describes the author association `COLLABORATOR` as "invited to collaborate", which doesn't say that they can write | The reporter asks for the author's permission instead |
| "Pull requests: read" lists conversation comments, review comments and reviews. The permission lookup is under "Metadata: read" | The token needs nothing more. This wasn't tried with a real one |
| Of the repository's last 100 comments on issues and pull requests, 97 were by the owner's account and 3 by bots. The newest 40 were read by their first lines, and nearly all were audit reports and tracking lines of the kind that agents post | The account doesn't tell a person from an agent, so agents need [a name of their own](#our-own-agents-comments) |

### Finding them

- **Every 2 minutes,** and after each event, the reporter runs a query of all watched pull requests with their comments and reviews: who wrote each one, who edited it last, and when. For five pull requests of this repository that cost 5 points, so 150 of the hour's 5,000. New heads are then found that soon as well. The workflow runs keep [the sweep's](#events-and-the-sweep) pace.
- **The text comes last.** It is asked for one comment at a time, once that one is [sorted](#whose-comment-it-is), and only if it is to be relayed. Anybody may write a hundred comments of 64 KiB each, and with all of them in every answer a stranger could push the reporter past its unit's `MemoryMax=192M` whenever they liked. If somebody edited a person's comment in between, it is sorted again at the next read.
- **A failure of these reads puts off only them,** and never a check's result, unless GitHub asks to wait or Muster is down.
- **`review.submitted` joins the types of each stream.** Streams are only for runs at `ci`, so elsewhere a review waits for the next read, like any comment.
- **It also watches runs that went back to `build`,** where a comment matters most. Going back removes the evidence that named the pull request, so the reporter keeps the number in its state directory (`<project>.pulls.json`), for as long as the run lives. If that is lost, the comments are found when `build` passes again. During a run's first `build` nothing names the pull request yet, so a comment on an early draft waits until `build` has passed. It isn't lost.
- **It reads the 100 comments changed last,** and further pages while a page holds something new or a comment still waits, 20 pages at most. Reviews can't be sorted by their last change, so it reads them all, up to 2,000.
- **It leaves out** a review that isn't submitted yet, a comment that somebody hid on GitHub, and a review with no text at all, unless it requests changes.
- **A closed or merged pull request** is watched no more, and neither are its comments. Nor are those on one from a fork, which [the reporter leaves alone](#what-it-reports-and-when) altogether.

### Whose comment it is

The first row that fits:

| Author | What happens |
| --- | --- |
| A login named with `--agent-login` | One of our agents. Skipped |
| Any other bot or app, as GitHub says | Skipped, whatever its permission. It is logged, and `--dry-run` counts it. Bots quote other people's text, such as changelogs |
| Has `admin` or `write` permission, but whoever edited the comment last is one of the two above, has no such permission or can't be told | Skipped and logged. The words may not be the author's any more |
| Has `admin` or `write` permission | A person whose word counts |
| Anybody else, a deleted account included | From outside |

**A review is one comment here:** each of its comments on the code has an author and an editor too, and all of them have to be people whose word counts.

The permission comes from `GET /repos/{owner}/{repo}/collaborators/{login}/permission`, asked for the author, and for the last editor if that is somebody else, once for each comment and for each edit of it, just before the comment is written. Within one read it is asked only once for an account that can't write, so that a flood of a stranger's comments costs one question; that somebody can write is never remembered. Agents and bots need no such question. GitHub maps the maintain role to `write` and triage to `read`. If it doesn't answer, the comment waits for the next read: the reporter never guesses. An ordinary user account that a program uses counts as a person if it can write.

### Our own agents' comments

Agents used to post as the owner's account, so nothing on GitHub told their comments from the owner's. The user decided on 2026-12-29 that they post through a GitHub App of the owner's, under a name such as `muster-agent[bot]` ([decision 9](#decisions-for-the-user)). Commits and pull requests stay the owner's.

- **The reporter is told the names:** `--agent-login 'muster-agent[bot]'`, once for each, in its unit. It is an option and not a key in `config.toml`, because a `muster` from before that key would refuse the whole file.
- **A name that ends in `[bot]` matches only a bot.** GitHub's GraphQL answers give a bot's login without that ending, and REST with it: `dependabot` and `dependabot[bot]`. The reporter compares the kind of account as well, so a person who registers the bare name isn't taken for the App.
- **Without any, the list is empty.** Whatever an account that can write posts is then a person's word. Somebody whose agents post from such an account either gives them one of their own or leaves `--comments-since` out. Muster depends on no App: it is only one way to have such a name.
- **What is left:** an agent that gets around [the guard](#how-our-agents-post) and posts as the owner is taken for the owner. The worker's rules say to ask the orchestrator when a comment reads like an agent's report.

### How our agents post

With a command of `rex-agent`, not a script in `tools/`:

```text
rex-agent comment N --body-file FILE [--repo OWNER/NAME]     a comment on a pull request's conversation
rex-agent comment N --reply-to ID --body-file FILE           an answer to a comment on the code
rex-agent comment N --review FILE                            a review, with comments on the code
rex-agent comment --issue N --body-file FILE                 a comment on an issue
rex-agent comment --check                                    tries the setup and posts nothing
```

It is in `rex-agent` because the installed copy is the one that uses the key, never a branch's own version of a script, and because the guard hook that goes with it is there too. A review is always sent as `COMMENT`, never as an approval or a request for changes.

**What it may publish.** A worker runs this command outside its sandbox, and what it posts is public. So it must not be a way to publish any file that the user can read:

- **Only a file of the task.** `FILE` must be a regular file inside the worker's worktree or its share folder, as `rex-agent`'s record of the run names them. A caller that isn't a worker, such as the orchestrator, may use the checkout that it runs in, unless that holds the user's whole home. Nothing under a `.git` is taken, and nothing of another git checkout inside those folders, such as a submodule or a clone: that is another project's.
- **Only `rex-agent`'s own record counts.** The run folder must be one under `~/.claude/rex-agent/runs`, whatever `REX_AGENT_RUN` says: a folder elsewhere could name any folder as its worktree. For the same reason the command refuses another `HOME`, `REX_AGENT_HOME` or `REX_AGENT_CONFIG` than the user's own.
- **The opened file is what is checked,** not its name: `rex-agent` opens it, asks the system for its real path, and reads from the same handle. So a symbolic link that leads out is refused, and so is a file with a second hard link, also one that was made while the file was being opened. The worktree and the share folder are themselves opened from the root one name at a time, and none of those may be a link: a worker can put a link in place of a folder that it may write.
- **Only on the repository of the caller's checkout.** This holds for every caller, the orchestrator included, so that the text of one project can't land on another, a private one's on a public one for example. For a worker it is the origin that `rex-agent` recorded when it spawned the worker; for any other caller, the present origin of the checkout that it runs the command in. `--repo` may only repeat that repository, and outside a checkout the command refuses. Of more than one URL of `origin`, the first counts, which git fetches from. It must be a github.com URL: a local path or an ssh alias is refused, since it could be any repository, and so is a path with a `%` in it. To post on another repository, the orchestrator runs it in a checkout of that one.
- **Two kinds of worker are held to less.** One that was already running when `[comments]` was turned on, or that an older `rex-agent` spawned, has no recorded origin, so its checkout's present origin counts. And a Codex worker's commands may not get `REX_AGENT_RUN` (where the repository has a `.codex/` of its own, or the worker has no worktree). It then counts as any other caller: it posts files of the checkout that it runs the command in, on that checkout's present origin, and none from its share folder. **So such a worker can change to another checkout, or change its checkout's origin, and post there** if `app.toml` lists that repository. This is accepted, because it can already `git push` there with the user's sign-in.
- **No text that looks like a secret:** a private key's header, the known forms of tokens such as `ghp_`, `github_pat_`, `ghs_` and `sk-`, or a Muster token that this machine's files hold: the machine's own, the worker's claim token and every other run's. Those are plain hex, which no pattern tells from a hash, so they are compared, whatever their case and with spaces or line breaks in them. This holds for every caller, and for each text in a review. The message names the kind and the line, and never quotes it.
- **At most 60,000 bytes.** The longest comment in this repository has 20,000 characters.

**What it does each time:**

1. It reads the text and checks it as above, before it touches the key.
2. It reads `app.toml` and checks the key file by its permissions alone: there, the user's own, and mode 600 in a folder of mode 700.
3. It makes a JSON Web Token that is valid for 5 minutes, and signs it with `openssl dgst -sha256 -sign <the key's path>`. `openssl` opens the key. `rex-agent` never reads it.
4. It exchanges that for an installation token, narrowed to the one repository and to [the permission that this post needs](#what-the-app-may-do). GitHub's limit for such a token is one hour. Without an `installation_id` in `app.toml` it first asks GitHub for the repository's installation.
5. It runs `gh api` with that token, and prints the new comment's link.
6. It revokes the token (`DELETE /installation/token`), also when the post failed or the command was stopped. A second try has a token of its own, and both are revoked. A signal (SIGINT, SIGTERM, SIGHUP or SIGQUIT) is only noted as it comes and acted on between two steps, so it can't cut off the call that returns the token or the one that revokes it; a `gh` that is still waiting is ended. If the revocation fails, GitHub's answer with the token gets lost, or the command is killed outright, the token ends by itself within the hour.

**A clean environment.** `openssl` and `gh` are started by absolute path, from fixed system folders or from `rex-agent`'s settings, never by the caller's `PATH`. Their environment is built from nothing and holds only what they need. So a worker's `PATH`, `OPENSSL_CONF`, `GH_HOST`, `GH_DEBUG` or proxy settings don't reach them. `rex-agent`'s own calls go to `api.github.com` and use no proxy setting either.

**What stays out of transcripts and logs.** The signed JSON Web Token and the installation token are never in an argument, a file or the output. `rex-agent` makes the calls for tokens itself, and gives the token only to the `gh` child, as `GH_TOKEN`. That child's `GH_CONFIG_DIR` is an empty folder, so it can't fall back to the owner's sign-in. What `gh` prints is kept back, and an error is told by its HTTP status and `rex-agent`'s own words.

**If anything is missing, it refuses.** With no key, no `app.toml`, a key that others can read, a token that GitHub refuses, or a file or text that isn't allowed, it posts nothing, says which of these it is and exits with an error. It never posts as the owner instead. The worker then puts the text in its report.

**Where the key lives,** on each machine whose agents post:

| File | What |
| --- | --- |
| `~/.config/muster-agent/app.pem` | The App's private key, mode 600, in a folder of mode 700. Each machine has a key of its own, so one can be revoked alone |
| `~/.config/muster-agent/app.toml` | `app_id`, `repositories = ["OWNER/NAME"]` and, if the user likes, `installation_id`. No secret |
| `~/.config/rex-agent/config.toml` | `[comments] app = "~/.config/muster-agent"`, which turns the command and the guard on |

**The guard hook** then refuses these to Claude and Antigravity workers, for the repositories in `app.toml`, and names the command to use instead:

- `gh pr comment`, `gh pr review` and `gh issue comment`, and `gh pr` or `gh issue` with `close` or `reopen` and `--comment`;
- a `gh api` call that writes (POST, PUT, PATCH or DELETE) with `comments`, `replies` or `reviews` anywhere in its path, so an edit of an existing comment or a review's `events` too, or that sends a GraphQL mutation for a comment or a review;
- any command that names `~/.config/muster-agent`. The worker's settings also keep its file tools out of that folder: a deny rule for reading and for writing, for Claude and for Antigravity alike. Antigravity's terminal sandbox hides `~/.config` anyway.

**A command that names no repository**, with no `-R`, URL or `GH_REPO=` of its own, goes where `gh`'s folder and variables take it. The guard judges it by the checkout only when it is one plain command by itself: blanks, words of letters, digits and `_./:,@%+-` (and `=` right after one of those), and single-quoted text. Everything else is refused, whether or not a shell would change anything there: another command, a variable or a wrapper in front, double quotes, backslashes, redirections, heredocs, comments, `{...}`, `!` and a `&`. So `-b 'costs $5'` passes and `-b "hi"` doesn't. The message says to name the repository with `-R OWNER/NAME` or to use `rex-agent comment`. This assumes no shell alias for these words. By the checkout, the hook's folder (for Antigravity, the call's own `Cwd` where it gives one) and the worker's own, it is refused when one can lead `gh` to a repository in `app.toml`:

- by any URL that `git remote -v` lists, its path percent-decoded, on whatever host, since ssh's config can map a host name to github.com. So a mirror on another host with the same owner and name is refused too, and the message names the remote;
- by what `gh repo set-default` recorded (`remote.<name>.gh-resolved`), also when that names a repository the guard can't tell;
- where it can't tell for sure: a remote's URL with whitespace, `#`, `?`, bytes that aren't UTF-8 or a `%` left after decoding, a line of `git remote -v` that it can't read, or a checkout with no remote.

Reading comments stays allowed. If the setting is there and `app.toml` can't be read, the guard refuses these for every repository. Without the setting nothing changes, so other users of `rex-agent` see no difference. It also refuses `rex-agent comment` unless it stands by itself: with a variable set in front of it, whichever that is, after an `export` or a `set` with options, inside `{ }` or an `if`, through a wrapper or a shell's text, or on another machine with `--host`. The command runs outside the sandbox, and its environment says whose files it may post and, with `PYTHONPATH` for example, what it runs.

**What the guard doesn't stop.** Its threat model is mistakes, and the ways around a refusal that a well-meaning agent plausibly tries (another spelling, a wrapper, a path, another order of the flags, a variable in front), not a determined adversary: a form that only an adversary would write is a known limit, not a bug. It reads commands, so it misses a call inside a script, as [the merge rule's](development/pull-requests.md#what-the-guard-hook-enforces) does, or run by a program such as `awk`, `perl -e` or `fd -x`. It also misses `curl` with the owner's token, an alias made with `gh alias set` or a shell alias from an earlier call or the shell's own files, a name that isn't written out (a variable, a substitution, a glob or `$'…'` escapes), a program or a path in a variable, and a GraphQL query read from a file; `tools/rex-agent/SKILL.md` lists the limits of its reading in full. Where a variable or a substitution names the command, as in `$X -n gh …`, a guarded name anywhere in its words refuses it, also one that would only be searched for (`$RG -n pkill`). A repository that the command names, with `-R`, a URL or its own `GH_REPO=`, is taken at its word, also where a variable or `xargs` adds another `-R` after it; and the guard reads one command line, so not what an earlier one left in a shell that the agent's tool keeps, such as an exported variable. It also misses, for the App's folder, a `cd` in two steps, a glob in its name and a copy of all of `~/.config`. Codex workers and the orchestrator have no hook, only the rule in AGENTS.md. And it keeps the key from a mistake, not from a hostile agent: any process of the same user can read the file. The same goes for the token while a post runs, since such a process can read `gh`'s environment.

### What the App may do

The App has two permissions on this repository, as the user makes it, and GitHub adds Metadata: read by itself. It has no webhook, and can be installed only on the owner's account.

| Permission | What it is for | The token of a post asks for |
| --- | --- | --- |
| **Pull requests: read and write** | Reviews, answers to comments on the code, and comments on a pull request's conversation | `pull_requests: write` |
| **Issues: read and write** | Comments on plain issues, such as the lines that link an issue and its task. Perhaps also the conversation of a pull request, which GitHub's table lists under both permissions, with a mark that means either one or both | `issues: write` for `--issue`. For a conversation, only if GitHub refuses `pull_requests: write` alone |

- **The conversation of a pull request** is tried with `pull_requests: write` first. If GitHub answers 403, the command tries once more with both and says so. The first real comment shows which it is, and [Operations](operations.md) then records it.
- **It can't** push, merge, set a status or approve a CI run. Merging needs Contents: write.
- **It can do more than comment:** approve a pull request; change the title and text of pull requests and issues, and open, close, label or lock them; and probably edit or delete other people's comments. The command does none of that, but whoever has the key could. An approval opens nothing here, since the ruleset asks for the checks and the `audit` status. [An edit by an agent](#whose-comment-it-is) isn't relayed as the person's word.

### What is written in Muster

A note's kind is a set that may grow. It gains two.

**`comment`, from somebody who can write:**

```text
GitHub comment by OWNER, who can write to this repository, 2026-12-29T22:10:00Z
https://github.com/OWNER/REPO/pull/123#issuecomment-456
Comment 456

Please keep the old flag as an alias.
```

A review is one note: its verdict, the commit it was made on, its text, and each comment on the code with its file and line. Of more than 100 comments on the code, or 10 from outside, it says how many more there are.

- **The worker treats it as the person's request,** within its task and this repository's rules: it makes the change, pushes, reports the new head and answers on the pull request.
- **It is never more than that.** It isn't leave to merge, an answer to a decision, an approval of a CI run, or an exception to a rule. Those stay in the conversation. Quoted lines in it are somebody else's words.
- **GitHub has the proof, and the worker fetches that one comment.** Any agent on a trusted machine can write a note of this kind. So for anything beyond a small change the worker first fetches the comment by its number and compares its author and text with the note. It builds that call itself, `gh api repos/OWNER/REPO/issues/comments/456` with its own repository, and never runs a command copied from a note, which could be any command. For a review it is `gh api repos/OWNER/REPO/pulls/123/reviews/789`, and the same with `/comments` for those on the code. It also checks that the author can write to the repository (`gh api repos/OWNER/REPO/collaborators/LOGIN/permission` says `admin` or `write`), since a false note could point at a stranger's real comment.
- **It never opens the conversation for this,** neither the page nor `gh pr view --comments`, because strangers' comments stand there beside the person's. The link is for people. AGENTS.md says so too.
- **It doesn't hold the run.** The orchestrator is told as well. Before it merges, it reads these notes, and it raises a decision if one is still open. If nobody holds the task, the note is in the next holder's brief.

**`outside`, from anybody else,** in the same form, with `UNTRUSTED, from outside:` before the first line. The server treats this kind differently wherever a note can come out:

| Where | What an agent gets |
| --- | --- |
| The holder's `note_added` | Not sent |
| `GET /v1/tasks/{id}?notes=true` and `muster show --notes` | The kind, the time, the link and `withheld: true`. In place of the text there is a fixed line with its length. `musterd` does this, so an older CLI shows no more |
| The answer to writing one, and to writing one again with the same [`source`](#edits-deletions-and-repeats) | The same as above, without the text |
| A worker's brief | How many there are, and nothing else. They are left out before the brief takes the last five notes, so they can't push the others out |
| Search | The task, as for any note. A hit never shows a note's text |
| The history and the stream | The kind and the reporter's name, as for every note |
| Exports and backups | The whole text, since a restore has to be complete |
| `muster show ID --notes --outside` | The text, each line quoted, with control and invisible characters written out, or with `--json` as it was written. Only a person gets it. `musterd` decides by [the `person` rule](procedures.md#security) that decisions have: an agent named `human`, with no launcher. So the orchestrator is refused as well, under its own name. The CLI refuses it too while `MUSTER_TASK` or `MUSTER_TOKEN` is set, and the guard hook refuses it to workers. That stops a mistake, not a hostile agent |
| The UI | The link and the length. The text comes at a key press, which the UI asks for as the person, with the same characters written out |

### Who is told of a comment

One notice kind is new: `comment`, for subscribers that name it, so the orchestrator runs `muster watch --notice step --notice comment`. A person can subscribe too, with a webhook to a phone.

- **It has two fixed texts:** `muster-118: a person commented on the pull request`, and `muster-118: somebody from outside commented, for a person to read`. Nothing that a stranger chose is in it, not even their name.
- **A holder who also subscribes** gets only `note_added` for a person's comment.
- **For one from outside, the orchestrator tells the user,** with the link. It doesn't pass on the text, and `musterd` doesn't give it to it. The user then replies on the pull request, which reaches the worker as a `comment`, or tells the orchestrator, which writes a note in its own words.
- **It isn't a decision for a person,** because an open decision holds the run. Any stranger could then stop every merge, and a task holds only 20 decisions.

### Edits, deletions and repeats

- **A note may name its `source`:** a line of at most 300 characters that `musterd` doesn't interpret, unique within the task. A second note with the same source writes nothing and gets the first one as its answer, without the text if that is an `outside` one. Notes without a source are as before.
- **The reporter's source** is the comment's link and the time of its last edit. For a review that is the latest edit among its text and its comments on the code.
- **So no comment is written twice.** After a restart, a broken stream, a lost answer or a restore, or with a second reporter, everything is offered again and only what is missing is written. The reporter keeps no position of its own that could be wrong.
- **An edited comment is a new note,** with the whole new text, that says which note it replaces. It is sorted anew, so an edit can also bring a comment from an account that has gained or lost its permission since.
- **A deleted comment** is only missing from the list. At each full sweep the reporter asks GitHub for every recorded one that it no longer sees. If GitHub doesn't have it either (404), a person's comment gets one more note, which says that it was deleted and shouldn't be acted on any more. For one from outside nothing is written.
- **Muster can't delete a note.** A comment that somebody removed from GitHub, because it held a secret for example, stays in Muster and its backups. `muster doctor`'s secret scan warns of token-shaped text, as for every note.

### Limits

- **Length.** The text is cut at 64 KiB, or 16 KiB from outside, and the note says so. The longest of the 100 comments above has 20,000 characters.
- **Number.** A task takes 20 `outside` notes, an edit counting as one. After that one more says that there are others, and no further one is written or told, or its text read. So a flood costs at most 21 notices and about 340 KiB for each task.
- **A flood can't hide a person's comment,** since the reporter reads on past it. That costs requests. Locking the conversation on GitHub ends it.

## Phase 2: the webhook, a sketch

The user decided on 2026-12-29 not to build this now, and only to come back to it if the reporter falls short ([decision 6](#decisions-for-the-user)). It isn't ready to build either. This part says what phase 2 is for, its shape, and what a full design must settle.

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

**What the reporter can be made to do.** It runs `gh` with fixed arguments and a number and a repository that were checked, never through a shell. No text from GitHub goes into a report, a notice or a command. Comments go into notes, as [below](#comments-and-prompt-injection). On GitHub it only reads, apart from its own event subscriptions.

**What its token is worth.** Whoever takes it can read this repository's pull requests and Actions, which are public anyway, spend the owner's rate limit, and end the owner's event subscriptions. It can write nothing, so it can't change what GitHub shows. Any process of the same user on that host can read it, as it can the other credentials there ([What your own processes can do](security.md#what-your-own-processes-can-do)). That is why it is this narrow token and not a full sign-in, which could push and merge. If it leaks, revoke it on GitHub, make another and restart the unit.

### Comments and prompt injection

Anyone can comment on a public pull request, and an agent may take what it reads for an instruction.

- **Through Muster, outside text reaches no agent that doesn't ask for it.** It is withheld from every ordinary answer, left out of briefs, and in no notice ([What is written in Muster](#what-is-written-in-muster)).
- **GitHub itself stays open.** An agent that runs `gh pr view --comments` reads everything there. [AGENTS.md](../AGENTS.md#outside-contributions) says to read it as data, and nothing here enforces that.
- **Outside text can be passed on by somebody who is trusted.** If an agent repeated a stranger's words in a comment from the owner's account, they would come back as the owner's. So the orchestrator passes on the link and never the words.
- **A person's comment is as safe as their account.** Whoever holds an account that can write can already push.
- **What agents post is public.** `rex-agent comment` takes only the task's own files and refuses text that looks like a secret ([what it may publish](#how-our-agents-post)). A secret in an ordinary form, such as a password in a sentence, gets through.
- **The App's key** lets its holder post as our agents, and more ([what the App may do](#what-the-app-may-do)). It can't make a comment count as a person's, and it can't merge. If it leaks, delete it in the App's settings on GitHub and make another. The other machines' keys go on working.
- **The worst case** is a stranger's or another agent's wish relayed as a person's. The worker then makes a wrong change in its own pull request. CI, an audit by another agent and [the merge rule](development/pull-requests.md#the-merge-rule) still stand between that and `main`.

### The webhook's secret

If phase 2 is built: whoever has it can forge deliveries, and so move a run past `ci` or back. They can't pass an audit, answer a decision or merge.

## Testing

No test talks to GitHub or to the live server.

| Piece | How |
| --- | --- |
| Judging a snapshot | A pure function, with a case for each row of the tables above. The snapshots are recorded from this repository and cut to the fields used: green, a draft's skipped run beside a real one, a cancelled run with `check-macos` failed, a queued run without it. Made by hand, some as files and some in the tests: a cancelled check in a failed suite, in a cancelled one and in a successful one; a check skipped because a job it needs failed; a broken workflow file; a conflict with no workflow runs; a run from a fork on the same commit. Also a job of a later attempt than its workflow run, one with no conclusion, a required job missing from a failed second attempt, whose reason mustn't say that it failed, a conflict that only one of the two reads shows, and one whose head arrived at `ci` a minute ago in a round that began an hour ago. One recorded from a real re-run of failed jobs. One test goes through every pair of a workflow run's and a job's conclusion, and none in a completed workflow run is pending |
| Order and repeats | A property test with a fixed seed: any order and repetition of wake-ups ends in the same report, and a re-run and a new round between any two reads never fail that round on the old result. One of its three workflows has a job with the name of another's. Three planted mistakes make it fail: a workflow run that hasn't completed left out, the second read of the run left out, and that of the workflow runs |
| The reporter | A stand-in `gh`, written with `muster_testkit::script::write_executable`, that answers from files and prints events when told to. Muster is `Rig::surreal()` of the CLI's contract tests (`crates/muster/tests/contract/rig.rs`): the real router over the real store, on a throwaway SurrealDB. `MemStore` keeps no procedures, so it can't serve here. CI sets `MUSTER_REQUIRE_SURREAL=1`, so these tests can't be skipped there. They are built twice, as all contract tests are, directly and through the connection helper. In the second build `Rig::forwarded` shows that nothing of the reporter's went through it. They cover a pass, a failure, a new head, a head that moves mid-report, an exit of `gh`, a refused subscription, a subscription to Muster that is removed or loses its kind, a sleep and the 10 minutes (an injected clock), and a second reporter. Also a workflow that is still running and has a job of a required check's name, two steps with `checks` in one procedure, a pull request whose jobs can't be read beside one whose can, and a list of jobs over several pages |
| The token | On the same rig: `gh` gets it in its environment and in no argument; the log and the errors never hold it, a refused token (401) included; a token file that others can read is refused |
| Being away | On the same rig: with `gh` failing, the reporter starts, gets notices and polls, and its `last_seen` doesn't move. After a good read it does |
| The gates | `decide_step`'s tests already cover repeats, stale heads and authors. New ones cover the form of `checks` and the holder's `step` notice |
| The unit and the installer | The installer's steps and its `--dry-run`, as on Linux and as on macOS, against stand-ins for `systemctl`, `launchctl`, `muster` and `gh`: a token that GitHub refuses is never kept, and none is ever shown or in an argument. `systemd-analyze verify` on the unit. CI also starts the unit under its own user's systemd, with a stand-in `muster` that looks at what it was given: the token, its state folder, and no other place to write |
| Sorting comments | A pure function, with a case for each row of [Whose comment it is](#whose-comment-it-is), for a bot's login with and without `[bot]`, and for a person whose login is the App's bare name. Planted mistakes make tests fail: the association taken for the permission, no answer taken for `write`, the editor not looked at, and an editor who has lost the permission taken for one who has it |
| Posting as the App | `tools/test_rex_agent_comment.py`: Python tests beside `rex-agent`'s others, with a key made for the test, the real `openssl`, a stand-in `gh` and a local server in place of GitHub. The JSON Web Token's signature and claims are right. The token asks for one repository, and for the permission of its kind of post: `issues: write` only with `--issue`, or after a 403 on a conversation. The key and both tokens are in no argument, file, output or log, also when GitHub answers 401. The token is revoked after a failed post too, and whenever a signal comes: while it is asked for, during the post and during the revocation. With the key missing, readable by others or refused, `gh` never runs. `--check` warns of a permission beyond the two, and of one that is missing |
| What may be published | On the same stand-ins, each refused before the key is touched: a symbolic link to a file outside, a hard link, a path with `..`, a file in neither folder, one under `.git`, a folder or a pipe, a private key or a token in the text or deep in a review's file, and 60,001 bytes. Also a link in place of the share folder, the worktree or a folder above them, a hard link made while the file is opened, a file of another git checkout inside the folder, an `origin` that isn't on github.com, and another repository than that of the caller's checkout, whoever calls. The message never holds the secret. With a false `gh` and `openssl` first in `PATH`, and `OPENSSL_CONF`, `GH_HOST`, `GH_DEBUG` and proxies set, the real ones run and see none of it. A planted mistake, checking the name and not the opened file, makes a test fail |
| The guard for comments | Each refused form in [the list](#how-our-agents-post), a PATCH and a DELETE of a comment by its number and a review's `events` included, also in `sh -c`, after `env` and with `-R`. Reading comments, another repository, and a machine without the setting pass. An unreadable `app.toml` refuses |
| Repeats of comments | On the rig: any order and repetition of reads, a restart, a lost answer and a second reporter end in the same notes. An edit, an edit back to the first text, a deletion, and the 21st comment from outside |
| Outside text | On the routes, the CLI and the UI's view over `MemStore`, since `musterd` withholds above the store: a comment with a word of its own, which is in none of the ways out in [the table](#what-is-written-in-muster) but the export and a person's `--outside`: also not in the answers to writing the note and to writing it again. `outside=true` is refused to an orchestrator's name and to `human` with a launcher. Five outside notes leave the last five others in the brief. The notices are compared whole |
| What is asked of GitHub about comments | The queries' braces, and that the regular one asks for nobody's text. Answers made by hand, of the fields that the queries ask for. The queries themselves were tried once by hand on this repository, on 2027-01-01 |
| By hand, at the install | `muster report github --once --dry-run` with the real token, which writes nothing. With `--comments-since` it also shows how each comment would be sorted |

## Building it

### muster-787: the reporter

Four pull requests, in this order. The second and third can be built side by side.

1. **Contract** (`contract`): `checks` on a step, in `muster-core`'s `procedure/definition.rs`, `muster-api`'s `StepBody` and `StepView`, `openapi.yaml`, and the contract tests and goldens; and the doctor check's name, `DoctorCheck::Reporters` in `muster-api/src/response.rs`, with its schema and its wire-name test. An export and an import carry `checks`. No migration, since a definition is a flexible object.
2. **Server** (`lane: server`): the holder's `step` notice (`muster-core/src/run_notice.rs`, `musterd/src/notifier.rs`), and what the `reporters` check does: `[health] reporters` in the configuration, and `musterd/src/doctor.rs`. Updates [Notices](notices.md) and [Operations](operations.md).
3. **The command** (`lane: cli`): `crates/muster/src/commands/report.rs`, with `report/judge.rs` (pure), `report/github.rs` (the two reads and the token) and `report/streams.rs` (the children). The CLI stays synchronous: a thread for each child and one for the inbox, into one channel. Updates [CLI and API](cli-and-api.md).
4. **This deployment** (`lane: ops`): `deploy/systemd/muster-report-github.service`, `install-pc.sh --reporter`, and the LaunchAgent with `install-local-mac.sh --reporter`; `cargo xtask deploy` restarting the reporter where it runs, so that it isn't left on the old binary; `checks` in `procedures/pr.toml`; `rex-agent` leaving a green `step` in the worker's inbox ([how](#who-is-told)); [Operations](operations.md) with [the install](#installing-it), the token's renewal, and the unit's 192 MiB, which come on top of the 1,904 MiB that [N9](requirements.md) gives SurrealDB and `musterd`; [Security](security.md) with the token, and the [quick start on macOS](quickstart-macos.md); and AGENTS.md, both skills, [Procedures](procedures.md) and [Pull requests](development/pull-requests.md), which then say that the reporter reports CI and the orchestrator does it by hand only when the reporter is away.

#### Installing it

On the server's host, as the user that runs `musterd`, with no `sudo`. It is a step the user takes, when they choose to:

1. **Make the token** on GitHub, under Settings > Developer settings > Fine-grained tokens: the owner's account, only this repository, Pull requests: read and Actions: read, a year.
2. **Run the installer.** `--dry-run` prints each change and makes none:

   ```sh
   bash deploy/install-pc.sh --reporter --dry-run
   bash deploy/install-pc.sh --reporter
   ```

   It is for the project `muster`, or for the installed job's on a rerun, unless `--project` names another.

   It does this, and running it again changes only what is missing or old:
   1. checks that `muster status` works and that `gh` is there, and says so if it is older than 2.105.0, since then there are only sweeps;
   2. asks on a terminal whether to relay [people's comments](#phase-1b-comments-from-people), and which accounts agents post from. `--comments`, `--agent-login` and `--no-comments` answer that. A rerun keeps the answer and the time it was given;
   3. asks for the token on the terminal, without showing it. It takes only a fine-grained one, and never as an argument. It keeps a file that is there;
   4. runs `muster report github --once --dry-run` with it, reads one workflow run and one pull request, and stops if GitHub refuses any of it. Only then does it write a new token to `~/.config/muster/github.token`, with mode 600. It also opens one event stream for a few seconds and says whether GitHub takes the token there, since its pages don't say so for a fine-grained one. If it doesn't, the install goes on with sweeps only;
   5. installs the unit in `~/.config/systemd/user`, enables it and starts it. The user lingers already, for `musterd`.
3. **Add** `reporters = ["pc:ci-reporter"]` to `[health]` in `musterd.toml`, and restart `musterd`.

**The unit** is hardened as `musterd.service` is: `NoNewPrivileges=yes`, `ProtectSystem=strict`, `ProtectHome=read-only`, `PrivateTmp=yes`, with a `StateDirectory=` for its lock and `gh`'s empty configuration. It has `Restart=always`, with 30 seconds between tries, and comes after `musterd.service` without needing it, so a deploy that stops `musterd` doesn't stop the reporter.

**A new token,** before the old one expires: `--reporter --new-token` asks for it, tries it, replaces the old one only if GitHub takes it, and restarts the unit, since systemd copies the credential at each start.

**`--reporter --uninstall`** stops the unit and removes it, its state and the token file. The token itself is revoked on GitHub.

**On a Mac that runs `musterd`:** `bash deploy/install-local-mac.sh --reporter` does the same with a LaunchAgent, `dev.muster.report-github`.

#### Deploying it, and going back

1. Install `rex-agent` with slice 4 on every machine where workers run (`bash tools/rex-agent/install.sh`), so that [a green result doesn't wake them](#who-is-told). Then deploy `musterd` and the CLI, at slice 3 or later.
2. Define `pr` again, with `checks`. New runs follow it, and live runs keep their version. The reporter leaves those alone, so the orchestrator goes on reporting `ci` and new heads for them by hand until they end.
3. [Install the reporter](#installing-it), and subscribe the orchestrator to `step`.

**After step 2, `musterd` can't simply go back to a binary from before slice 1.** That one refuses fields it doesn't know when it reads a definition from the store too, not only when one is defined. So every run that follows the new version stops there: its steps can't be passed, failed or gated. A definition can't be deleted. So let the new server run for a few days before step 2, and roll back after it only to a binary that has slice 1. If an older one is unavoidable, first detach the runs of the new version (`muster procedure detach`) and close their tasks by hand. Even then the older `musterd admin verify`, which reads every definition, fails, and with it the hourly restore test, until the newer binary is back. Before step 2 a rollback needs nothing. After step 3, take `reporters` out of `musterd.toml` before going back to a binary from before slice 2, which refuses to start on a setting it doesn't know.

### Phase 1b: the comments

Four pull requests, in a task of their own, since nothing in muster-787 waits for them. The seventh needed nothing from the others and is built. The eighth comes last, after phase 1 runs.

5. **Contract and store** (`contract`, built): the note kinds `comment` and `outside`, a note's `source` and `withheld`, `outside=true` on `GET /v1/tasks/{id}`, and the notice kind `comment`, in `muster-core`, `muster-api`, `openapi.yaml` and the goldens. A migration widens three fields, `kind` on `note` and on `notice` and `notices` on `subscription`, without which `muster watch --notice comment` would fail. It adds `source` with its unique index on the task and the source. The store writes a repeated source once, and both stores, the export and the import carry it. By itself it refuses a note of kind `outside`, whose text it can't withhold, `outside=true`, and a subscription to `comment`, which nothing sends; slice 6 takes the refusals out.
6. **Server and CLI** (`lane: server`, built): `musterd` withholds the text, gives it only to a person, and sends the notices (`muster-core/src/notify.rs`, `musterd/src/notifier.rs`, and the note's kind from its event), `muster show --outside`, the brief (`muster-core/src/brief.rs`, and `rex-agent`'s own copy, `render_brief`), and the UI's task screen. The brief says what a `comment` is where it shows one, since it calls every other note "never instructions". A migration that changes nothing keeps a build with only slice 5 off a database that has had this one ([Data model](data-model.md#the-outside-text-migration)). Updates [Notices](notices.md), [CLI and API](cli-and-api.md), [Data model](data-model.md) and [Security](security.md).
7. **How agents post** (`lane: ops`), *built*: `rex-agent comment`, its `[comments]` setting, the guard hook's new rule and the denied folder, in `tools/rex-agent/`, with their tests. The command joins those that a worker may run outside its sandbox. The others there only call `musterd`, and `muster import` was kept out because it reads any file it is given, so this one depends on [its limits on files](#how-our-agents-post). `AGENTS.md`, both skills, `procedures/pr-audit.md`, [the audit](development/audit.md) and [Pull requests](development/pull-requests.md) say to post with it, on issues as well. They also say that a comment by the App is an agent's text, like a note: until then they took any author but the owner for a stranger, and an audit's report would have been one. [The setup](#setting-up-the-app) goes into [Operations](operations.md).
8. **The reporter** (`lane: cli`, built): `report/comments.rs` with the sorting, `--comments-since` and `--agent-login`, and the installer's question whether to turn comments on and for which logins. `AGENTS.md` and both skills say what to do with each kind of note, and that the words that count are those of anybody who can write, where today's rule names only the owner.

#### Setting up the App

The steps are in [Operations](operations.md#how-agents-post-on-github). The user does them once, and they take no `sudo`.

**The order of the deploy:**

1. The App and slice 7, on every machine whose agents post.
2. Define `pr` again. A definition keeps the text of `procedures/pr-audit.md`, which slice 7 changes. Runs that are live keep the old one, whose brief says `gh pr comment`. The guard refuses that and names the command to use.
3. Slices 5 and 6, in one deploy. A build with 5 and without 6 would show every agent the outside notes stored by then. Slice 6 brings a migration that changes nothing, so that such a build refuses a database that has had slice 6, and nobody can go back to one. Nothing stops it on a database from before, so never deploy one ([Operations](operations.md#install-and-update)).
4. Slice 8, with `--agent-login` and `--comments-since`. By then agents have stopped posting as the owner.

To turn it off, take `--comments-since` out of the unit. After the migration an older `musterd` finds a schema it doesn't expect and doesn't start, as after any migration ([Schema migrations](versioning.md#schema-migrations)).

### muster-788: the webhook

Not now ([decision 6](#decisions-for-the-user)). If the reporter falls short in use, its first pull request is the full design, which answers [the eight points above](#phase-2-the-webhook-a-sketch) from recorded deliveries. The slices follow from it: the second source in the reporter, the listener in a crate of its own, then the unit, the runbook, and the changes to [Security](security.md) and [Topology](topology.md). The user types the `sudo` steps, changes the tailnet's policy and creates the webhook.

## Decisions for the user

The user decided all nine on 2026-12-29: the first eight as recommended, except the second, and the ninth in a way of their own.

1. **Where are the required checks named?** **Decided:** in the procedure's definition (`checks`), so a run pins them. GitHub's ruleset can't show a check that hasn't reported.
2. **Where does the reporter run?** **Decided:** on the server's host, the PC in this deployment, which is always on, with a [read-only token](#its-github-token) for this repository and not a full `gh` sign-in. The design had recommended the Mac.
3. **Is a preview feature acceptable?** **Decided:** yes, because the sweep does the same job up to 2 minutes later if GitHub withdraws it.
4. **When is a failure reported?** **Decided:** when its workflow has finished. The worker then hears every failure of that workflow at once, and a re-run is never mistaken for a failure.
5. **What happens when a required check was cancelled or skipped, and nothing runs again?** **Decided:** after 10 minutes the run goes back, with a reason that says so. That covers a job that ran out of time and a pull request still a draft.
6. **Is the webhook built at all?** **Decided:** not now, and only if the reporter falls short in use. Its full design would come to the user first.
7. **Is the holder told of a green result?** **Decided:** yes, in its inbox, without waking the worker.
8. **Does a merge conflict send the run back?** **Decided:** yes, if it kept the checks from starting, after the same 10 minutes.
9. **How are our agents' comments told from the owner's?** **Decided:** agents post through a GitHub App of the owner's, and the reporter skips [the logins it is told](#our-own-agents-comments). Commits and pull requests stay the owner's. The design had recommended a hidden marker in the owner's comments.
