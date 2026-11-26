# Overview

## Summary

**Muster** (working name) is a shared task queue for the Claude Code and Codex agents on the Mac and the Debian PC. One SurrealDB server on the PC holds every project's tasks and the dependencies between them. Agents on either machine claim work atomically, so no two agents ever take the same task.

It joins three things that exist today only in separate tools: a dependency graph of work (Beads' idea), atomic claims that hold across both machines, and claims tied to the life of a `rex-agent` worker. When a worker finishes, its task closes. When it dies, its claim is released. When a task becomes ready, the orchestrator is told, and when a worker's lease is running out, the worker is: every notice waits in its recipient's inbox, and is pushed to agents that ask for it.

### Goals

- One source of truth for agent work across both machines. A claim made on the Mac is seen at once on the PC.
- `muster ready` answers "what can be started now" in under 50 ms from either machine at home.
- Workers get their brief from the task, and their report lands back on the task.
- No stale claims. A claim lives only as long as the agent holding it keeps renewing it.
- Every change is recorded, so the history of a task can be replayed.
- Plain enough to maintain as SurrealDB moves: one schema file, one storage module.

### Non-goals

- A project-management tool for people. GitHub Issues stays where team work lives.
- Accounts for other people. The only users are you and your agents.
- Writing while the PC can't be reached. The CLI fails with a clear error; it never keeps a second copy that could diverge.
- Messaging between agents. Muster's notices are about tasks, from `musterd` to an agent; agents still talk to each other through `rex-agent tell`, which is also one of the ways Muster pushes a notice (the `rex` adapter, [Notices](notices.md#push-adapters)).
- A web interface in the first versions. The CLI and its JSON output come first.

## System overview

Five parts do the work: the `muster` CLI on each machine, `musterd` and SurrealDB on the PC, the backup jobs, and the existing `rex-agent`, whose `rex-agent tell` is the `rex` push adapter. Every arrow that changes task state ends at `musterd`.

```mermaid
flowchart LR
  subgraph mac["Mac (laptop, sleeps)"]
    magents["Orchestrator and workers<br/>Claude Code and Codex in Rex"]
    mcli["muster CLI"]
    mbackup["Backup job (launchd)<br/>daily 03:00"]
    p7[("Samsung P7<br/>encrypted copies")]
  end
  subgraph pc["Debian PC (always on)"]
    pagents["Workers on the PC<br/>Claude Code and Codex"]
    musterd["musterd<br/>API on the tailnet, port 7070<br/>reaper, notifier and inboxes"]
    surreal[("SurrealDB 4.0 (SurrealKV)<br/>127.0.0.1:8000 only")]
    exports[("Hourly exports<br/>age-encrypted")]
  end
  magents -- runs --> mcli
  mcli -- "HTTP over Tailscale" --> musterd
  pagents -- "muster CLI" --> musterd
  musterd -- "its only client" --> surreal
  surreal -- "surreal export, hourly" --> exports
  musterd -- "push, rex adapter (rex-agent tell)" --> magents
  musterd -- "push, rex adapter (rex-agent tell)" --> pagents
  musterd -- "push, webhook adapter" --> webhooks["Webhooks named<br/>in musterd.toml"]
  exports -- "SSH, daily" --> mbackup
  mbackup -- "verify, keep" --> p7
```

Agents on either machine run the `muster` CLI, which calls `musterd` over Tailscale. Only `musterd` touches SurrealDB (its `musterd admin` commands included), apart from `surreal export`, which `muster-backup.timer` runs on the PC each hour; the Mac copies the exports to the P7 each night. `musterd` also releases expired leases, and writes notices into their recipients' inboxes, which any agent reads with `muster inbox`; to an agent that has set a push target it also pushes them, through `rex-agent tell` or a webhook ([Notices](notices.md)).

### One claim, end to end

1. A worker on the Mac runs `muster claim uwb-17 --json`, or `rex-agent spawn --task` runs it for the worker.
2. The CLI sends `POST /v1/tasks/uwb-17/claim` with the Mac's token, the agent's name (from `MUSTER_AGENT`, which `rex-agent` sets) and an idempotency key.
3. `musterd` checks the peer with Tailscale and the token, then asks `muster-core` whether the claim is allowed.
4. In one SurrealDB transaction, `musterd` rechecks readiness, writes the claim and status, and appends a `claimed` event.
5. The commit succeeds, or conflicts and is retried ([Concurrency](concurrency.md)). The answer, with the claim token, goes back as JSON with exit code 0; otherwise the CLI exits with the reason, such as 3 (already claimed), 5 (busy) or 6 (unreachable).
6. The notifier sees the event and writes a `claimed` notice into the inbox of each subscriber that asked for one, batched with other changes from the same 5 seconds, then pushes it to those with a push target. From now on the worker, as the holder, gets its task's holder notices, such as `lease_expiring`, with no subscription.
