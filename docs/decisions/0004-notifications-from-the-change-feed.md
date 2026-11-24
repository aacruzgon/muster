# 0004. Notifications are read from SurrealDB's change feed, not live queries

- **Status:** accepted
- **Date:** 2026-11-23

## Context

The notifier tells orchestrators when tasks become ready, blocked, closed or expired ([rex-agent integration](../rex-agent-integration.md)). The first design used live queries. A live query lives only as long as its connection, so a `musterd` restart would silently lose every change made while it was down. Event record ids don't follow commit order either, so a cursor over them could skip an event that committed late.

## Decision

- `task` and `event` are defined with `CHANGEFEED 30d`.
- The notifier reads changes with `SHOW CHANGES ... SINCE <versionstamp>` from a cursor it saves after each delivered batch, in commit order.
- Notices are batched for 5 seconds. A notice that can't be delivered is logged and dropped: `muster ready` stays the source of truth.

## Consequences

- A restart neither loses nor repeats notices, within the 30-day feed window.
- The change feed's behaviour on SurrealKV in 4.0.1 is a Phase 0 check ([Risks](../risks.md), open question 7).
- `GET /v1/stream` can be served from the same feed.
