# 0006. Notices go to an inbox; the holder is told automatically; push is an adapter

- **Status:** accepted; on 2026-11-26 [ADR 0008](0008-observability-and-health-notices.md) added a subscriber kind, `health`, which names no task and which a subscription gets only by naming it. The rest stands
- **Date:** 2026-11-26

## Context

Until now a notice went only to a subscribed address, in practice the orchestrator, and the only way it travelled was `musterd` running `rex-agent tell` ([ADR 0004](0004-notifications-from-the-change-feed.md), F14). That left two gaps:

- **Nothing told a worker about the task it holds.** A worker whose lease was running out, whose task the orchestrator took back, or whose task another agent wrote a note on heard nothing until its next `muster` call failed or it happened to look.
- **Anyone not using Rex got no notices at all,** and a notice to a sleeping Mac was logged and dropped. An agent in a plain terminal, in another tool or on a machine without `rex-agent` had no way to be told anything.

The change feed, the overlap and the cursor of ADR 0004 already find every change reliably. What was missing is somewhere for a notice to wait, and a way to reach a recipient that doesn't depend on one terminal or tool.

## Decision

Decided by the user on 2026-11-26. [Notices](../notices.md) is the full description.

1. **Two kinds of recipient.**
   - **The holder, automatically.** While an agent holds a claim, `musterd` sends it the holder notices for that task, with no subscription: the claim already names the agent (`claim.agent`). They start with the claim and end with it, after the notice that ends it (`taken_back` or `expired`).
   - **Subscribers.** `muster watch` stays, for watching a project or every project. A subscription belongs to the agent that makes it, not to a free-form address: its record id is `[agent, project]`, `NONE` for every project. `rex-agent spawn --task` still subscribes the orchestrator, which runs it as itself.
2. **Notice kinds,** all in one set, a growing set in `/v1` ([Versioning](../versioning.md#cli-and-server-compatibility)):
   - to the holder: `lease_expiring` (less than `[leases] warn_before` is left, default one renewal interval, 5 minutes, because renewals stopped arriving; the reaper finds these as it finds expired leases), `taken_back` (the claim was ended by someone other than the holder: `block --force`, or a release or close by the orchestrator), `expired` (the lease expired), `note_added` (another agent added a note to the task);
   - to subscribers: `ready`, `blocked`, `closed`, `expired`, as before, and `claimed` (a task in the project was claimed).

   Phase 4's open items `muster ask` / `answer` and the "no progress" notice stay Phase 4 decisions; when decided, they deliver through the inbox, as an `answered` notice to the asker and a `no_progress` notice to subscribers, added to the set then.
3. **Every notice goes into its recipient's inbox, in the database.** A `notice` record holds the recipient agent, the kind, the task, the event it came from and when it was created. The notifier writes these rows from the change feed, then pushes; ADR 0004's overlap, set of delivered stamps and cursor are unchanged. Each agent has a read position. Notices are kept 30 days, then removed by the reaper's cleanup, as `request` rows are after 24 hours. A notice to an agent that is away waits in its inbox instead of being dropped.
4. **Fetching works for any agent, from any terminal or tool.** `muster inbox [--wait DURATION] [--peek] [--json]` shows the unread notices and advances the read position (`--peek` doesn't), and `--wait` long-polls up to 60 seconds for the first one. The API has `GET /v1/inbox` (with `after` and `wait`) and the advance as its own operation. For Claude Code in any terminal, a Claude Code hook can run `muster inbox` and add what it prints to the agent's context: the recipe for agents `rex-agent` didn't start. Codex workers have no network, so their watcher fetches the inbox for them and relays it.
5. **Push is optional, through adapters.** An agent may set one push target, kept on its `agent` record, with `muster push <target>` and `muster push --off`:
   - `rex`: `musterd` runs `rex-agent tell <the agent's own id> "<notice>"` on the PC, as before; an agent id such as `mac:w-build-3` is already a `rex-agent` address. The target is always the agent itself, so no caller can make `musterd` message another session.
   - `webhook:<name>`: an HTTP POST of the notices as JSON, signed with HMAC-SHA256 under the webhook's secret (the body alone; a replay is dropped by its notice number), with no redirect followed (a 3xx is a failed push), to a webhook defined in `musterd.toml` (`[push.webhook.<name>]`, with `url` and `secret`). Webhooks are defined only in the server's config, never through the API, so no caller can point `musterd` at an arbitrary URL.

   `rex-agent spawn` sets `rex` for each worker it starts, and for the orchestrator it subscribes only if the orchestrator has no push target yet; each worker's hooks also run `muster inbox` on every prompt, so a notice whose push failed reaches it on its next turn. Rex stays the best-supported path; it is no longer the only one. Push is at least once and batched per recipient over the existing 5 seconds. A failed push is logged and the notice stays in the inbox. Every notice carries its id, and recipients drop repeats (`rex-agent` does, R5).
6. **Muster's own model stays tool-neutral.** Agents, inboxes and push targets are described without assuming Rex; Rex appears as one adapter, and in the [rex-agent integration](../rex-agent-integration.md).

## Consequences

- F14 covers both kinds of recipient, and a new requirement, F16, says notices don't depend on any one terminal or tool ([Requirements](../requirements.md)).
- The schema gains a seventh main table, `notice`, and `counter:notices`; a subscription's id and its agent field change; the agent record gains a push target and a read position ([Data model](../data-model.md)). That is a contract change of its own, K11, the first task of Phase 3, before R4 builds the notifier on it ([Roadmap](../roadmap.md#phase-3-rex-agent-integration)).
- A notice is no longer lost when its recipient is away: it waits up to 30 days. `muster ready` stays the source of truth for what can be started; the inbox is the record of what an agent was told.
- `musterd` still runs as `acruzgon`, because the `rex` adapter runs `rex-agent tell`, which needs that user's SSH keys and Claude Code session sockets ([Operations](../operations.md)). The webhook adapter needs neither.
- `musterd.toml` now holds secrets, the webhooks', so it is kept at mode 600, and a leaked secret is rotated there ([Risks](../risks.md)).
- A slow or failing push can't hold up an inbox: the rows are written first, each push has a timeout, and the cursor is saved when the pushes have finished or timed out.
- Notice ids replace event ids as what a recipient drops repeats by, since some notices (`lease_expiring`, and `ready` when a deferral ends) come from no event.

## Alternatives considered

- **Workers subscribe themselves.** Each worker would run `muster watch` for its own task when spawned and `--off` when done. The claim already names the holder, so a subscription would only copy it, and a copy can go stale: a worker that dies without unsubscribing, a claim taken over by another agent, a revive after expiry. Holder notices that follow the claim can't drift from it.
- **Push only through `rex-agent`.** It is what existed, and Rex stays the best-supported path. But it leaves every agent outside Rex with nothing, and a notice to a sleeping Mac is dropped. Storing every notice first and pushing as an option fixes both, and lets Rex be one adapter among others.
- **Webhook URLs set through the API.** Any agent could then make `musterd`, which runs on the PC inside the tailnet, send requests to any address it can reach, internal services included. Named webhooks in the server's config, chosen by name, keep the set of destinations in the operator's hands; an agent picks one but can't add one.

## Updates

- **2026-12-08**. See [Webhook formats](../notices.md#webhook-formats) and [Webhook filters and quiet hours](../notices.md#webhook-filters-and-quiet-hours) for the expanded webhook contract.
