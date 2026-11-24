# rex-agent integration

`rex-agent` ties every claim to a live worker. A worker gets its task when it is spawned, renews the lease while it runs, and gives the task back if it dies, so a claim never outlives the agent that made it.

## Spawning from a task

- `rex-agent spawn --task uwb-17 --role build` claims `uwb-17` as `mac:<worker name>`, then spawns the worker. A spawn that got exit 6 retries under the same worker name, so a claim that did commit is returned rather than refused.
- `rex-agent spawn --next --project uwb` claims the top ready task. Epics are never handed out; exit 2 means nothing is ready.
- The claim token is stored in the run's `meta.json` and passed to the worker as `MUSTER_TASK` and `MUSTER_TOKEN`, with its name as `MUSTER_AGENT`, so the worker can add notes and close the task itself. The CLI reads `MUSTER_AGENT` for the agent name, and `MUSTER_TOKEN` for the claim token of the task `MUSTER_TASK` names, so the worker needs neither flag for its own task ([CLI and API](cli-and-api.md#commands)). For any other task the CLI sends no token from the environment: a worker that closes a task it found to be a duplicate, or blocks one, isn't mistaken for a holder that lost its lease. A worker that orchestrates others can still take a task back with `--force`, which ignores its own `MUSTER_TOKEN`.
- The brief is built from the task: title, body, acceptance criteria, file hints, the last notes, and what it blocks. Instructions are added for closing it (`muster close $MUSTER_TASK --report -`) once the acceptance criteria pass, or blocking it with a reason.
- A spawn whose claim fails doesn't start a worker. Exit 3 means someone else has the task.

**Codex workers.** Codex's sandbox usually has no network, so a Codex worker can't run `muster` itself. Its watcher, which already runs outside the sandbox, acts for it. A final message whose first line is `DONE`, or `BLOCKED: <reason>`, becomes `muster close` or `muster block --on person --reason <reason>` with the message as the report. Any other final message becomes a `report` note (`muster note --kind report`), and the task stays in progress. The watcher also renews the Codex worker's lease, on every turn event and every 5 minutes while a turn runs.

## What each worker event does

| Worker event (hook) | Muster action |
| --- | --- |
| Spawned (`spawn --task`) | `claim`, lease 15 minutes |
| Prompt submitted, and a timer every 5 minutes while a turn runs | `renew` |
| Turn finished (Stop hook) | The report becomes a `report` note; `renew` |
| Worker ran `muster close` | Task closed; `rex-agent` tells the orchestrator, as today |
| Worker ran `muster block` | Task blocked with its reason; the orchestrator is told |
| `rex-agent close NAME` | `release`, with the last report as a note, unless `--done` (then `close`) or `--blocked REASON` (then `block --on person`) |
| Pane gone or program exited (found by `status`, `wait` or `revive`) | `release`, with a note that the worker died |
| Mac asleep, or anything else that stops the worker silently | Nothing runs; the lease expires and the reaper releases the task, unless the worker wakes first ([Concurrency](concurrency.md)) |
| `rex-agent revive` after a Rex restart | `renew` with the stored token; exit 4 (the lease was taken, released or ended by `--force`) tells the revived worker to stop |
| A worker hangs but keeps renewing | The orchestrator takes the task back: `muster block ID --force`, then `unblock`; the worker gets exit 4 on its next call |

## Notifications

- `muster watch --project uwb --notify mac:alancruz-ad` adds a subscription: by default to tasks becoming ready, blocked, closed or expired (`--notice` picks some, `--until` makes it lapse, `--off` removes it). `rex-agent spawn --task` subscribes its own orchestrator automatically.
- The notifier in `musterd` tails SurrealDB's change feed ([ADR 0004](decisions/0004-notifications-from-the-change-feed.md)). It delivers each change set as soon as it reads it, and each poll re-reads an overlap of the last 5 seconds, measured in versionstamp terms, dropping the stamps it has already delivered: a commit's changes can become visible after a newer commit's, so a plain cursor could pass one before it appears. It saves its cursor after each delivered batch (the last versionstamp delivered, plus one), and runs `rex-agent tell <address> "[muster] uwb-18 is ready: unblocked by uwb-17"` on the PC. The `HOST:NAME` routing built on 2026-11-23 carries it to either machine. Readiness isn't an event, so the notifier reads a closed blocker's dependants, and scans for deferrals that ended, to find tasks that became ready.
- Delivery is at least once: a restart loses nothing but may repeat the last batch and the overlap before it. Every notice carries its event id, and `rex-agent` drops one it has already seen.
- While the PC's clock is behind the newest versionstamp in the feed, as after a clock step back and a SurrealDB restart, `musterd` refuses writes (exit 5), so no commit can get a stamp the notifier has already passed ([ADR 0004](decisions/0004-notifications-from-the-change-feed.md#decision)).
- Changes are batched for 5 seconds, so closing an epic's last subtask gives one message, not ten.
- A notice that can't be delivered (the Mac asleep) is logged and dropped. The task state is always in the database, and `muster ready` is the source of truth; notices are only a convenience.

**Later: a fan-out loop.** `rex-agent fanout --project uwb --max 4 --role build` keeps up to 4 workers busy: each time one closes or releases a task, it claims the next ready task and spawns another worker. It is built from the pieces above, so it comes last ([Roadmap](roadmap.md)).

## What `rex-agent` shows

`rex-agent status` and `peers` gain a task column (`uwb-17 in_progress`). The Rex init.lua agent picker shows the task title beside each worker.
