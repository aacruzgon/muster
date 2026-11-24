# Task lifecycle

A task has four statuses, and only `in_progress` holds a claim. Readiness isn't a status. It's computed at read time: an `open` task is **ready** when every task that blocks it is closed and it isn't deferred.

```mermaid
stateDiagram-v2
  [*] --> open: create
  open --> in_progress: claim
  in_progress --> open: release, lease expiry
  in_progress --> closed: close
  in_progress --> blocked: block (claim given up)
  open --> blocked: block
  blocked --> open: unblock
  open --> closed: close as wontfix, duplicate or superseded
  blocked --> closed: close directly
  closed --> open: reopen
```

Work flows left to right. A claim takes a ready task to `in_progress`; closing it ends the flow. Releasing the task, or letting its lease expire, puts it back to `open`.

| Transition | Who may make it | Needs |
| --- | --- | --- |
| open → in\_progress (`claim`) | any agent | the task is ready |
| in\_progress → open (`release`) | the claim holder, or `rex-agent` when the worker closes or dies | the claim token |
| in\_progress → open (expiry) | the reaper in `musterd` | the lease ran out and wasn't renewed |
| in\_progress → closed (`close`) | the claim holder | the claim token, an outcome, a report |
| open or blocked → closed (`close`) | an orchestrator or you | outcome `wontfix`, `duplicate` or `superseded`; no claim exists |
| in\_progress or open → blocked (`block`) | the holder, an orchestrator or you | a reason and what it waits on (`person`, `task`, `external`) |
| blocked → open (`unblock`) | an orchestrator or you | — |
| closed → open (`reopen`) | an orchestrator or you | a note saying why |

- **Deferral** isn't a status either. A task with `defer_until` in the future stays `open` but isn't ready. Deferring a parent hides its subtasks from `ready` too.
- **Waiting on another task** isn't `blocked`. That is what a `blocks` edge expresses, and readiness already accounts for it. `blocked` is for waiting on something Muster can't see: a person's answer, a review, an outside service.
- **Epics** close when their last subtask closes, if they were created with `--auto-close`. Otherwise the orchestrator closes them.
- **Duplicates.** Closing a task as `duplicate` requires a `duplicates` edge to the task it duplicates, so the history always points at the surviving task.
- **Closing a blocked task.** An orchestrator or you can close a blocked task directly, with outcome `wontfix`, `duplicate` or `superseded`. Its former holder can't, since a blocked task has no claim.
- **Reopening** clears `outcome` and `report`. Both stay in the `closed` event and as a `report` note, so nothing is lost.
