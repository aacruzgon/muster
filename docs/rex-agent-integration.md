# rex-agent integration

`rex-agent` ties every claim to a live worker. A worker gets its task when it is spawned, renews the lease while it runs, and gives the task back if it dies, so a claim never outlives the agent that made it.

## Spawning from a task

- `rex-agent spawn --task uwb-17 --role build` claims `uwb-17` as `mac:<worker name>`, then spawns the worker.
- `rex-agent spawn --next --project uwb` claims the top ready task.
- The claim token is stored in the run's `meta.json` and passed to the worker as `MUSTER_TASK` and `MUSTER_TOKEN`, so the worker can add notes and close the task itself.
- The brief is built from the task: title, body, acceptance criteria, file hints, the last notes, and what it blocks. Instructions are added for closing it (`muster close $MUSTER_TASK --report -`) once the acceptance criteria pass, or blocking it with a reason.
- A spawn whose claim fails doesn't start a worker. Exit 3 means someone else has the task.

**Codex workers.** Codex's sandbox usually has no network, so a Codex worker can't run `muster` itself. Its watcher, which already runs outside the sandbox, acts for it. A final message whose first line is `DONE`, or `BLOCKED: <reason>`, becomes `muster close` or `muster block` with the message as the report. Any other final message becomes a `report` note, and the task stays in progress. The watcher also renews the Codex worker's lease, on every turn event and every 5 minutes while a turn runs.

## What each worker event does

| Worker event (hook) | Muster action |
| --- | --- |
| Spawned (`spawn --task`) | `claim`, lease 15 minutes |
| Prompt submitted, and a timer every 5 minutes while a turn runs | `renew` |
| Turn finished (Stop hook) | The report becomes a `report` note; `renew` |
| Worker ran `muster close` | Task closed; `rex-agent` tells the orchestrator, as today |
| Worker ran `muster block` | Task blocked with its reason; the orchestrator is told |
| `rex-agent close NAME` | `release`, with the last report as a note, unless `--done` (then `close`) or `--blocked REASON` |
| Pane gone or program exited (found by `status`, `wait` or `revive`) | `release`, with a note that the worker died |
| Mac asleep, or anything else that stops the worker silently | Nothing runs; the lease expires and the reaper releases the task, unless the worker wakes first ([Concurrency](concurrency.md)) |
| `rex-agent revive` after a Rex restart | `renew` with the stored token; if the lease was lost, the revived worker is told to stop |

## Notifications

- `muster watch --project uwb --notify mac:alancruz-ad` adds a subscription: by default to tasks becoming ready, blocked, closed or expired. `rex-agent spawn --task` subscribes its own orchestrator automatically.
- The notifier in `musterd` tails SurrealDB's change feed from a cursor it saves after each batch, so a restart neither loses nor repeats notices, and runs `rex-agent tell <address> "[muster] uwb-18 is ready: unblocked by uwb-17"` on the PC. The `HOST:NAME` routing built on 2026-11-23 carries it to either machine.
- Changes are batched for 5 seconds, so closing an epic's last subtask gives one message, not ten.
- A notice that can't be delivered (the Mac asleep) is logged and dropped. The task state is always in the database, and `muster ready` is the source of truth; notices are only a convenience.

**Later: a fan-out loop.** `rex-agent fanout --project uwb --max 4 --role build` keeps up to 4 workers busy: each time one closes or releases a task, it claims the next ready task and spawns another worker. It is built from the pieces above, so it comes last ([Roadmap](roadmap.md)).

## What `rex-agent` shows

`rex-agent status` and `peers` gain a task column (`uwb-17 in_progress`). The Rex init.lua agent picker shows the task title beside each worker.
