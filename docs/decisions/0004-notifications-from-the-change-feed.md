# 0004. Notifications are read from SurrealDB's change feed, not live queries

- **Status:** accepted
- **Date:** 2026-11-23

## Context

The notifier tells orchestrators when tasks become ready, blocked, closed or expired ([rex-agent integration](../rex-agent-integration.md)). The first design used live queries. A live query lives only as long as its connection, so a `musterd` restart would silently lose every change made while it was down. Event record ids don't follow commit order either, so a cursor over them could skip an event that committed late.

## Decision

- `task` and `event` are defined with `CHANGEFEED 30d`.
- The notifier reads changes with `SHOW CHANGES FOR TABLE ... SINCE <versionstamp> LIMIT <n>`, in commit order, looping until a page comes back short. `SINCE` includes its start and a page holds 100 change sets by default (1000 at most), one per commit, each with that commit's changes, so after each delivered batch the notifier saves the last versionstamp it read **plus one** as its cursor. The cursor is a file, `~/.local/state/muster/notifier-cursor`; a restore deletes it, and the notifier then starts at the feed's current end.
- Readiness is computed, not an event, so the notifier finds "became ready" itself: when a batch closes a blocker it reads the blocker's dependants, and a timer scans for deferrals that ended since its last scan (`Store::deferrals_ended`), since a deferral ending writes nothing.
- Notices are batched for 5 seconds. A notice that can't be delivered is logged and dropped: `muster ready` stays the source of truth.
- Delivery is **at least once**. The cursor is saved after a batch is delivered, so a crash between the two repeats that batch. Each notice carries its event id, and `rex-agent` drops a notice whose id it has already seen.

## Consequences

- A restart loses no notices within the 30-day feed window, and may repeat the last batch, which `rex-agent` drops.
- The change feed's behaviour on SurrealKV in 4.0.1 is a Phase 0 check ([Risks](../risks.md), open question 7), including concurrent writers: a versionstamp lower than one already read must never become visible later, or the cursor would skip it.
- `GET /v1/stream` can be served from the same feed.
