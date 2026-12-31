# Task lifecycle

A task has four statuses, and only `in_progress` holds a claim. Readiness isn't a status. It's computed at read time: a task is **ready** when it can be claimed now, which means

- it is `open`, or `in_progress` with a lease that ran out and that the reaper hasn't released yet (a claim can take it over: [Concurrency](concurrency.md));
- every task that blocks it is closed;
- neither it nor its parent is deferred;
- it isn't an epic.

```mermaid
stateDiagram-v2
  [*] --> open: create
  open --> in_progress: claim, or revive an expired claim
  in_progress --> in_progress: renew, or take over an expired lease
  in_progress --> open: release, lease expiry
  in_progress --> closed: close (holder, or --force)
  in_progress --> blocked: block (holder, or --force)
  open --> blocked: block
  blocked --> open: unblock
  open --> open: defer
  open --> closed: close as wontfix, duplicate or superseded, or any outcome with --force
  blocked --> closed: close directly
  closed --> open: reopen
```

Work flows left to right. A claim takes a ready task to `in_progress`; closing it ends the flow. Releasing the task, or letting its lease expire, puts it back to `open`.

| Transition | Who may make it | Needs |
| --- | --- | --- |
| open → in\_progress (`claim`) | any agent | the task is ready |
| in\_progress → in\_progress (`claim`, takeover) | any agent | the lease ran out; the old claim ends as expired |
| in\_progress → in\_progress (`renew`) | the claim holder | the claim token; the lease is live, or ran out with the task still claimable |
| open → in\_progress (`renew`, revive) | the last holder | its token; its claim **expired** (a released claim can't be revived), nobody claimed the task since, and the task is still claimable |
| in\_progress → open (`release`) | the claim holder, or its launcher (`rex-agent`, `muster run`) when the worker closes or dies | the claim token |
| in\_progress → open (expiry) | the reaper in `musterd` | the lease ran out and wasn't renewed |
| in\_progress → open (`expire-all`) | `musterd admin` | after a restore: any claim, live lease or not; it ends as expired |
| in\_progress → closed (`close`) | the claim holder | the claim token, an outcome, a report |
| in\_progress → closed (`close --force`) | an orchestrator or you | any outcome, `done` included, and a report |
| open or blocked → closed (`close`) | an orchestrator or you | outcome `wontfix`, `duplicate` or `superseded`; no claim exists |
| open or blocked → closed (`close --force`) | an orchestrator or you | any outcome, `done` included, and a report; no claim exists |
| in\_progress → blocked (`block`) | the claim holder | the claim token, a reason and what it waits on (`person`, `task`, `external`) |
| in\_progress → blocked (`block --force`) | an orchestrator or you | a reason and what it waits on |
| open → blocked (`block`) | anyone | a reason and what it waits on |
| blocked → open (`unblock`) | an orchestrator or you | — |
| closed → open (`reopen`) | an orchestrator or you | a note saying why |
| open → open (`defer`) | anyone | a date, or `--clear`; only an `open` task can be deferred |
| any → same (`edit`) | anyone | refused while another agent holds the claim, unless `--force` |

A spawned task whose run has left its round is void. An action that ends its claim and would leave it open or blocked closes it as `superseded` instead. Its ended claim cannot be revived (exit 4). Reopening a void task is refused (exit 1). Re-entering the step creates a task for the new round ([Procedures](procedures.md#gates)).

A claim that ends by release, close, block or `--force` moves to `last_claim` as **released**; one the reaper or `musterd admin expire-all` ends, or a claim takes over, moves there as **expired**. A block or close of a task nobody holds marks an expired `last_claim` **released** too, so the reaped holder's token can't revive the task after an `unblock` or `reopen`. The decision carries the new `last_claim`, and the store writes it as given: `muster_core::HolderDecision` for these, and the claim, renewal, reaper and expire-all decisions for a takeover, a revive and an expiry ([Concurrency](concurrency.md#leases)). A stale token is always "lease lost" (exit 4), never a rule error: a holder whose lease the reaper ended while it slept can still renew, close or block if nobody took the task, and a release of it succeeds and marks its `last_claim` released, so a renewal still in flight can't revive it ([Concurrency](concurrency.md#leases)).

Closing as `done` needs a claim or `--force`: the holder closes as done with its token, and an orchestrator or you with `--force`, whether another agent holds the task or nobody does.

"Who may make it" is a convention between agents. The server can't tell an orchestrator from a worker: it enforces only the machine token, the claim token and `--force`, which any process of the user on either machine can use ([Security](security.md#what-your-own-processes-can-do)). `rex-agent` refuses `--force` to its Claude and Antigravity workers.

- **Deferral** isn't a status either. A task with `defer_until` in the future stays `open` but isn't ready. Deferring a parent hides its subtasks from `ready` too; only the direct parent's deferral counts, not a grandparent's. `muster defer ID --clear` removes a deferral.
- **Waiting on another task** isn't `blocked`. That is what a `blocks` edge expresses, and readiness already accounts for it. `blocked` is for waiting on something Muster can't see: a person's answer, a review, an outside service. `--on task` means a task Muster doesn't track, such as an issue in another tracker.
- **Epics** are never ready, so `ready`, `muster claim` with no id and `rex-agent spawn --next` never hand one out. The orchestrator or you close an epic by hand. Closing an epic automatically when its last subtask closes (`--auto-close`) is left for Phase 4 ([Roadmap](roadmap.md#phase-4-scale-and-convenience)).
- **Duplicates.** `muster close ID --duplicate-of OTHER` adds `ID duplicates OTHER` if missing and closes `ID` as `duplicate` in one transaction. The usual claim and `--force` rules apply. A live run ends as abandoned. A worker may close a task nobody holds without a token. With `--duplicate-of`, the only allowed `--outcome` is `duplicate`, which the CLI supplies if omitted. Without the flag, `--outcome duplicate` still needs an existing edge. Other tasks that a merge finished are closed as `done` by [`tools/merge-pr --also-closes`](../tools/README.md#merge-pr).
  - `OTHER` can be in any project, open or closed. A missing task gives exit 2. Naming the task itself, a closed duplicate, or a task whose `duplicates` edges lead back to `ID` gives exit 1, even when the edge already exists. For a closed duplicate the error names a task it points to, if any. If `OTHER` closes as a duplicate later, follow its edges to find the surviving task. [Concurrency](concurrency.md#why-the-walks-locks-are-enough) explains the checks.
  - A closed duplicate keeps its edges until reopened. An [import](procedures.md#export-import-and-restore) can leave it without an edge if the original belongs to another project. If the original is already in the database, import adds the edge at once. Otherwise the edge waits for the original's project to be imported.
- **Closing a blocked task.** An orchestrator or you can close a blocked task directly, with outcome `wontfix`, `duplicate` or `superseded`. Its former holder can't, since a blocked task has no claim. With `--force` it can close it as `done` too, as it can an open task.
- **Taking a task back.** A worker that is hung but still renewing keeps its claim. An orchestrator or you take the task back with `muster block ID --force --on person --reason ...`, then `muster unblock ID`: the claim ends as released, the event records who forced it, and the worker gets "lease lost" (exit 4) on its next call. The same holds for a worker whose lease lapsed, such as one on a sleeping Mac, whether or not the reaper ended it yet. When the work is finished, such as a worker whose pull request merged but which died before closing, `muster close ID --force --outcome done --report ...` closes it as done in one step, whether the task is still `in_progress`, or `open` after the reaper ended the lease. The event records who forced it, and an expired `last_claim` is marked released.
- **A task that follows a procedure** is recovered through its run ([Procedures](procedures.md#ending-closing-and-detaching); `musterd` keeps these rules). While its run is live, `close --outcome done` is refused, even with `--force`: the task is done only when its run ends. A worker that died after opening its pull request is recovered with `muster step pass ID build --force --evidence ... --report -`, which moves the run on, and the run closes the task as `done` at its end. A task whose run can't go on is detached first (`muster procedure detach ID --reason ...`), after which the close above works as today.
- **An imported task has no claim.** A task exported as `in_progress` comes in as `open`, as if released, and no `last_claim` comes across, since an export carries no token ([Procedures](procedures.md#export-import-and-restore)). A spawned task whose round is void comes in closed as `superseded`, as if released.
- **Reopening** clears `outcome` and `report`. Both stay in the `closed` event and as a `report` note, so nothing is lost.
