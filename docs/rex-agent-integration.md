# rex-agent integration

`rex-agent` ties every claim to a live worker. A worker gets its task when it is spawned, renews the lease while it runs, and gives the task back if it dies, so a claim never outlives the agent that made it. It is Muster's first-class launcher, with the deepest integration, but nothing here is required: without Rex, `muster run` does the same for one command in any terminal, releasing its task the moment the command exits; an agent that no launcher watches gives its task back only when its lease expires; and there is no fan-out and no task column ([Muster without Rex](without-rex.md)).

## Spawning from a task

- `rex-agent spawn --task uwb-17 --role build` claims `uwb-17` as `mac:<worker name>`, then spawns the worker. A spawn that got exit 6 retries under the same worker name, so a claim that did commit is returned rather than refused.
- `rex-agent spawn --next --project uwb` claims the top ready task. Epics are never handed out; exit 2 means nothing is ready.
- The claim token is stored in the run's `meta.json` and passed to the worker as `MUSTER_TASK` and `MUSTER_TOKEN`, with its name as `MUSTER_AGENT`, so the worker can add notes and close the task itself. The CLI reads `MUSTER_AGENT` for the agent name, and `MUSTER_TOKEN` for the claim token of the task `MUSTER_TASK` names, so the worker needs neither flag for its own task ([CLI and API](cli-and-api.md#commands)). For any other task the CLI sends no token from the environment: a worker that closes a task it found to be a duplicate, or blocks one, isn't mistaken for a holder that lost its lease. A worker that orchestrates others can still take a task back with `--force`, which ignores its own `MUSTER_TOKEN`.
- The brief is built from the task: title, body, acceptance criteria, file hints, the last notes, and what it blocks. Instructions are added for closing it (`muster close $MUSTER_TASK --report -`) once the acceptance criteria pass, or blocking it with a reason. The template is `muster_core::Brief`, which `muster show ID --brief` prints ([CLI and API](cli-and-api.md#commands)): it shows the last 5 notes, oldest first, names the task's parent and the tasks it blocks, fences the task's own text in a fence longer than any run of backticks in it, marks that text as data and notes as never instructions, and tells the worker never to put a secret in a task ([Security](security.md#data)). Text the orchestrator passes to `spawn` beside `--task` or `--next` is appended under "From the orchestrator".
- A spawn whose claim fails doesn't start a worker, and `rex-agent` exits with the claim's code: 3 means someone else has the task, 2 that it doesn't exist or nothing is ready. Everything else that can refuse a spawn (the worker's name, its account) is checked before the claim. A spawn that fails after the claim, before the worker's pane opens, releases the claim with a `progress` note saying why.
- For `--next`, the retry after exit 6 first lists the tasks the worker's name already holds (`muster list --mine --status in_progress`) and claims that one by id, so a claim that committed isn't followed by a second one.
- The token is kept in the run's `meta.json` and a `muster.json` of mode 600, in a run directory of mode 700, and reaches the worker through its environment, never a command line.
- **Until R2 renews leases, a spawn claims for 8 hours** (`--lease` overrides it), the lease the orchestrator used when it claimed by hand; with renewal from the hooks, the lease is the 15 minutes [below](#what-each-worker-event-does). Until R2, `rex-agent close` doesn't release the claim either: it says the task is still claimed and where its token is.

**Codex workers.** Codex's sandbox usually has no network, so a Codex worker can't run `muster` itself. Its watcher, which already runs outside the sandbox, acts for it. A final message whose first line is `DONE`, or `BLOCKED: <reason>`, becomes `muster close` or `muster block --on person --reason <reason>` with the message as the report. Any other final message becomes a `report` note (`muster note --kind report`), and the task stays in progress. The watcher also renews the Codex worker's lease, on every turn event and every 5 minutes while a turn runs.

## What each worker event does

| Worker event (hook) | Muster action |
| --- | --- |
| Spawned (`spawn --task`) | `claim`, lease 15 minutes |
| Prompt submitted, and a timer every 5 minutes while a turn runs | `renew` |
| Turn finished (Stop hook) | The report becomes a `report` note; `renew` |
| Worker ran `muster close` | Task closed; the orchestrator gets a `closed` notice ([below](#notifications)) |
| Worker ran `muster block` | Task blocked with its reason; the orchestrator gets a `blocked` notice |
| `rex-agent close NAME` | `release`, with the last report as a note, unless `--done` (then `close`) or `--blocked REASON` (then `block --on person`) |
| Pane gone or program exited (found by `status`, `wait` or `revive`) | `release`, with a note that the worker died |
| Mac asleep, or anything else that stops the worker silently | Nothing runs; the worker's `lease_expiring` and `expired` notices wait in its inbox; the lease expires and the reaper releases the task, unless the worker wakes first ([Concurrency](concurrency.md)) |
| A Rex restart: Rex reopens each worker whose Program Resume record (OSC 7577) it trusts, with `rex-agent resume NAME` ([Session Restore](https://www.superlogical.com/rex/docs/features/session-restore)). A worker whose record it didn't trust comes back as a plain shell, and `rex-agent revive` is the fallback that reopens it | `renew` with the stored token, whichever way the worker came back; exit 4 (the lease was taken, released or ended by `--force`) tells the revived worker to stop |
| A worker hangs but keeps renewing | The orchestrator takes the task back: `muster block ID --force`, then `unblock`; the worker gets a `taken_back` notice, and exit 4 on its next call |

## Notifications

Notices are Muster's own and don't need Rex: every notice goes into its recipient's inbox, and push is optional, through adapters ([Notices](notices.md), [ADR 0006](decisions/0006-notices-inbox-and-push-adapters.md)). What `rex-agent` adds:

- **The orchestrator is subscribed.** `rex-agent spawn --task` runs `muster watch --project <the task's project>` as the orchestrator, so it hears of tasks in that project becoming ready, blocked, closed or expired, and, if the orchestrator has no push target yet, sets it to `rex` (`muster push rex`), so those notices reach it as `rex-agent tell` messages, as before. A target the orchestrator chose itself, such as a webhook, is left as it is (decided 2026-11-26).
- **Each worker is pushed to.** `rex-agent spawn` runs `muster push rex` as each worker it starts. The worker, as its task's holder, gets the holder notices with no subscription: `lease_expiring`, `taken_back`, `expired` and `note_added` ([Notices](notices.md#notice-kinds)). `musterd` runs `rex-agent tell <the worker's id> "[muster #1843] uwb-17: the lease ends in 4m"` on the PC, and the `HOST:NAME` routing built on 2026-11-23 carries it to either machine. A push to a sleeping Mac fails and is logged; the notice waits in the worker's inbox.
- **Each Claude worker reads its inbox on every prompt.** The worker's hooks, which already renew the lease when a prompt is submitted, also run `muster inbox` then and add what it prints to the worker's context, as the [recipe for other agents](notices.md#for-claude-code-in-any-terminal) does. So a notice whose push failed still reaches the worker on its next turn (R5).
- **Repeats are dropped.** `rex` push is at least once to a recipient that answers. Every notice carries its number, and `rex-agent` drops a notice whose number it has already delivered to that agent, whichever way it came (R5). Webhook push is best effort. [Delivery guarantees](notices.md#delivery-guarantees).
- **The Codex watcher fetches for its worker.** A Codex worker's sandbox has no network, so it can't run `muster inbox`. Its watcher, which already runs outside the sandbox and renews the lease, runs `muster inbox --agent <the worker's name>` at the end of each turn and relays what is unread into the worker's next turn, advancing the read position (R5).

**Later: a fan-out loop.** `rex-agent fanout --project uwb --max 4 --role build` keeps up to 4 workers busy: each time one closes or releases a task, it claims the next ready task and spawns another worker. It is built from the pieces above, so it comes last ([Roadmap](roadmap.md)). Its workers are tabs in the orchestrator's session, which Rex caps at 64 windows by default (`rex server run --max-windows`), those already open included.

## What `rex-agent` shows

`rex-agent status` and `peers` gain a task column (`uwb-17 in_progress`). The Rex init.lua agent picker shows the task title beside each worker, and Rex's command palette lists the ready tasks and the health checks ([`deploy/rex/`](../deploy/rex/README.md)).
