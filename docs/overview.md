# Overview

## Summary

**Muster** (working name) is a shared task queue for coding agents (Claude Code, Codex or any other), on one machine or several. One SurrealDB server, on any Linux or macOS host, holds every project's tasks and the dependencies between them. Agents on any machine that reaches it claim work atomically, so no two agents ever take the same task. This deployment runs it for the agents on the Mac and the Debian PC, with the server on the PC ([System overview](#system-overview)).

It joins three things that exist today only in separate tools: a dependency graph of work (Beads' idea), atomic claims that hold across machines, and claims tied to the life of the agent that holds them. When a worker finishes, its task closes. When it dies, its claim is released: at once when the launcher that started it sees it die (`rex-agent`, or `muster run` in any terminal), and otherwise when its lease runs out. When a task becomes ready, the orchestrator is told, and when a worker's lease is running out, the worker is: every notice waits in its recipient's inbox, and is pushed to agents that ask for it.

### Goals

- One source of truth for agent work across every machine. A claim made on one machine is seen at once on the others.
- `muster ready` answers "what can be started now" in under 50 ms (N2, measured in this deployment).
- **No guarantee depends on Rex, on Tailscale or on one host.** Rex gets the deepest integration (`rex-agent spawn --task` and `--next`, renewal from worker hooks, release the moment a worker dies, the Codex watcher, `fanout`, the `status` task column, the `rex` push adapter), Tailscale is this deployment's peer check, and the PC is this deployment's server. Muster's own model (agents, claims, notices, hosts) names none of them: without them you lose convenience, not correctness ([Muster without Rex](without-rex.md), [ADR 0007](decisions/0007-muster-outside-this-setup.md)).
- Workers get their brief from the task, and their report lands back on the task.
- No stale claims. A claim lives only as long as the agent holding it keeps renewing it.
- Every change is recorded, so the history of a task can be replayed.
- Plain enough to maintain as SurrealDB moves: one schema file, one storage module.

### Non-goals

- A project-management tool for people. GitHub Issues stays where team work lives.
- Accounts for other people. The only users are you and your agents.
- Writing while the server can't be reached. The CLI fails with a clear error; it never keeps a second copy that could diverge.
- Messaging between agents. Muster's notices are about tasks, from `musterd` to an agent; agents still talk to each other through `rex-agent tell`, which is also one of the ways Muster pushes a notice (the `rex` adapter, [Notices](notices.md#push-adapters)).
- A web interface in the first versions. The CLI and its JSON output come first.
- Windows. `musterd` and `muster` run on Linux and macOS; Windows is out of scope, as a server host and as a client (the bind, the Unix sockets, the service managers and `muster run`'s signals are Unix's).

## System overview

Muster's parts are the `muster` CLI wherever agents run, `musterd` and SurrealDB on one server host, and, optionally, the backup jobs and the push adapters' receivers. Every arrow that changes task state ends at `musterd`. The diagram is **this deployment**: five parts, the `muster` CLI on each machine, `musterd` and SurrealDB on the Debian PC, the backup jobs, and the existing `rex-agent`, whose `rex-agent tell` is the `rex` push adapter.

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

In this deployment, agents on either machine run the `muster` CLI, which calls `musterd` over Tailscale. Only `musterd` touches SurrealDB (its `musterd admin` commands included), apart from `surreal export`, which `muster-backup.timer` runs on the PC each hour; the Mac copies the exports to the P7 each night. `musterd` also releases expired leases, and writes notices into their recipients' inboxes, which any agent reads with `muster inbox`; to an agent that has set a push target it also pushes them, through `rex-agent tell` or a webhook ([Notices](notices.md)).

### One claim, end to end

1. A worker on the Mac runs `muster claim uwb-17 --json`, or `rex-agent spawn --task` (or, in any terminal, `muster run --task`) runs it for the worker.
2. The CLI sends `POST /v1/tasks/uwb-17/claim` with the Mac's token, the agent's name (from `MUSTER_AGENT`, which `rex-agent` and `muster run` set) and an idempotency key.
3. `musterd` checks the peer, with Tailscale in this deployment's `tailscale` mode ([Security](security.md#peer-check-modes)), and the token, then asks `muster-core` whether the claim is allowed.
4. In one SurrealDB transaction, `musterd` rechecks readiness, writes the claim and status, and appends a `claimed` event.
5. The commit succeeds, or conflicts and is retried ([Concurrency](concurrency.md)). The answer, with the claim token, goes back as JSON with exit code 0; otherwise the CLI exits with the reason, such as 3 (already claimed), 5 (busy) or 6 (unreachable).
6. The notifier sees the event and writes a `claimed` notice into the inbox of each subscriber that asked for one, batched with other changes from the same 5 seconds. It then attempts delivery to each recipient's push target as its settings allow. From now on the worker, as the holder, gets its task's holder notices, such as `lease_expiring`, with no subscription. [Push adapters](notices.md#push-adapters).
