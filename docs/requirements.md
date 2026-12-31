# Requirements

The hard requirement is atomic claims across every machine that reaches the server; every other requirement can bend before that one does. Each requirement has an id, so later sections and tests can name it. The requirements are the product's; where a target names a machine (the Mac, the PC, the P7), it is **this deployment's** target, measured on its hosts.

## Functional

| Id | Requirement |
| --- | --- |
| F1 | Projects group tasks. A repo maps to a project by its `origin` remote or path, a mapping held by the server (`muster project map`) so both machines share it, and cached by the CLI for 60 seconds. Nothing is committed into the repo. |
| F2 | A task has a title, a body (the brief), a kind (task, bug, epic, chore, question), a priority from 0 (urgent) to 4, labels, acceptance criteria and optional file hints. |
| F3 | Tasks link to each other: blocks, parent of (epics and subtasks), relates to, duplicates. |
| F4 | `ready` lists the tasks that can be claimed now, by priority, then age: open tasks (and in-progress tasks whose lease ran out and wasn't released yet) whose blockers are all closed, that aren't deferred, themselves or through their parent, and that aren't epics. |
| F5 | A claim is atomic. Of any number of agents claiming one task at once, exactly one wins, and the others get a clear "already claimed" error. |
| F6 | A claim is a lease. It expires unless renewed, and expiry returns the task to ready. |
| F7 | Closing a task records its outcome and the worker's report, and unblocks whatever waited on it. |
| F8 | A task can be set to blocked with a reason: waiting on a person, on another task, or on something outside. |
| F9 | Notes attach to a task: progress, findings, questions. |
| F10 | Every change is an event: who, when, what changed, from which machine. Renewals that only extend a live lease are the exception; a renewal that revives an expired claim is an event. |
| F11 | Full-text search over titles, bodies and notes. |
| F12 | Every command has `--json` output with a stable shape and documented exit codes. |
| F13 | Import from and export to JSONL, including from a Beads `issues.jsonl`, and (Phase 4) from a markdown plan. |
| F14 | Agents are told what concerns them, through notices ([Notices](notices.md)). The agent holding a claim is told, with no subscription, when its lease is about to run out, when the claim is taken back or expires, and when another agent adds a note to its task. A subscriber is told when a task in the projects it watches is claimed, becomes ready, is blocked or closed, or its lease expires. Every notice goes into the recipient's inbox, where it waits until fetched or 30 days pass. The notifier attempts push delivery as allowed by the recipient's target and its settings. |
| F15 | `rex-agent spawn --task ID` claims the task, builds the brief from it, and ties the claim to the worker. |
| F16 | Any agent can fetch its inbox with the CLI or API from any terminal. Optional push goes through `rex-agent tell` or a webhook that posts directly to a receiver of signed `NoticeBatch` JSON, a Slack or Discord channel, or a phone through ntfy. Webhooks can filter notices and observe quiet hours. [Push adapters](notices.md#push-adapters) |
| F17 | `muster run --task ID -- COMMAND` does for any command, in any terminal, what `rex-agent spawn --task` does for a worker: it claims the task, gives the command its claim, renews the lease while it runs, and closes, blocks or releases the task when it exits ([CLI and API](cli-and-api.md#muster-run)). |
| F18 | The server runs on any Linux or macOS host, with or without Tailscale: how it checks a connecting peer is a setting, `tailscale`, `local` or `token`, each with its own bind rules ([Security](security.md#peer-check-modes)). Apart from F15, which is Rex's own, no guarantee in F1 to F17, F19 or N1 to N9 depends on Rex, on Tailscale or on one host. |
| F19 | Failures are reported, not only queryable. `musterd` measures its latency, its notifier, its inboxes, its reaper, its store's deadline, its memory and its backups, `muster doctor` checks each, and when a server check changes level (to `warn` or `fail`, or back to `ok`) a `health` notice goes to every agent subscribed to it ([Operations](operations.md#health-and-observability), [Notices](notices.md#health-notices)). |

## Non-functional

| Id | Requirement | Target |
| --- | --- | --- |
| N1 | Correct claims across machines | Zero double claims under the concurrency tests in [Testing](testing.md) |
| N2 | Read latency, `ready` and `show` | Under 50 ms at p95 from either machine at home and under 250 ms over Tailscale away from home, for `ready` in one project and across every project at the scale in N4 ([#102](https://github.com/aacruzgon/muster/issues/102)). The live `muster doctor` check compares the last hour's server-side timings with the 50 ms at-home threshold. [Operations](operations.md#latency-against-n2-and-n3) |
| N3 | Write latency, claim and close | Under 100 ms at p95 at home; measured live at the server as N2 is |
| N4 | Scale | 50 projects, 10,000 tasks per project, 20 agents at once, 5 writes per second at peak. The tasks counted are every one ever created: tasks are never deleted ([`no_task_delete`](data-model.md#database-guards)), and search covers closed ones |
| N5 | Durability | A committed write survives a power loss on the server's host. The `SIGKILL` fault-injection test covers process crash safety. Power-loss durability relies on SurrealKV syncing every commit to disk. The deployment units pin `sync=every`, and `muster doctor`'s `database` check fails when the running systemd process sets any other sync mode. [Testing](testing.md#fault-injection) · [Database commit durability](operations.md#database-commit-durability) · [Issue #119](https://github.com/aacruzgon/muster/issues/119) |
| N6 | Recovery point | At most 1 hour of loss from a bad write or bug (hourly exports on the server's host); in this deployment, if the PC's disk dies, everything since the last copy to the P7: normally under 25 hours, longer while the Mac is away from the P7 (`muster doctor` warns at 26 hours) |
| N7 | Availability | Whatever the server host's is. No second server; when it can't be connected to, commands fail within 3 s; one that took the request and went silent, within 5 s. Both with a clear error. One exception, only through the [connection helper](cli-and-api.md#the-connection-helper): when the connection it kept has died unnoticed and the server can't be connected to either, the command fails within 5 s, not 3, since its request may have been sent. A command that connects by itself keeps the 3 s |
| N8 | Upkeep | A SurrealDB upgrade touches one storage crate and the schema file, nothing else |
| N9 | Footprint | Server under 2 GB (2 × 10⁹ bytes) of RAM at the scale in N4, SurrealDB and `musterd` together, each unit holding its share with `MemoryMax=` ([Operations](operations.md#services-on-the-pc)): `1536M` for SurrealDB, with its cache sizes set, and `368M` for `musterd` ([issue #151](https://github.com/aacruzgon/muster/issues/151)). At the scale in N4, measured on 2026-12-13 while SurrealDB still answered searches, the 2 GB held only with SurrealDB a little on swap (with no limit the two needed about 2.1 GiB). `musterd` now answers searches from [its own index](search-index.md), and the split stays until Phase 4's load test measures both again. At about 1,000 tasks, measured live on 2026-12-31, SurrealDB holds 350 to 610 MiB of RAM, with about 240 MiB more on swap, and `musterd` itself 60 to 75 MiB ([what a server needs](operations.md#what-a-server-needs-at-todays-size)). CLI starts in under 20 ms |

For N2 and N3, `muster doctor` also watches each command's server-side p99 over the last hour. The performance targets above are at p95. [Operations](operations.md#latency-against-n2-and-n3)
