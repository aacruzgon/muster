# 0003. Claims are leases with a token and an epoch

- **Status:** accepted
- **Date:** 2026-11-23

## Context

Agents crash, Rex servers restart and the Mac sleeps. A claim that lives until someone releases it would leave work hidden forever (Beads and beads_rust leave such claims to be cleared by hand). A plain timeout, on the other hand, punishes a Mac worker that slept past its lease although nobody else wanted the task. An independent review of the first design found that "renew if nobody claimed it since" could not be checked once the claim field was cleared, and that a task claimed and released by someone else in between would look unclaimed.

## Decision

- A claim is a lease: 15 minutes by default, renewed by `rex-agent` hooks and timers ([rex-agent integration](../rex-agent-integration.md)).
- Every claim carries a random **token**; renew, release and close must present it.
- Every claim increments the task's **`claim_epoch`**. When a lease expires or is released, the claim moves to **`last_claim`** (agent, token, epoch).
- A holder may renew an expired lease only if its token matches `claim` or `last_claim`, the epoch is unchanged, and the task is still claimable.
- A new claim may take over an expired lease directly; the reaper (every 30 s) is a cleanup, not a gate.
- A repeated claim by the agent that already holds the task returns its existing token.

## Consequences

- No stale claims, and no wasted work after a short Mac sleep in the common case.
- Every state change that could affect a claim writes the task record, so SurrealDB's commit-time conflict detection settles races ([Concurrency](../concurrency.md)).
- Tests must cover expiry, renewal after expiry, an intervening claim and release, and lost answers ([Testing](../testing.md)).
