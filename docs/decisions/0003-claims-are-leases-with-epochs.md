# 0003. Claims are leases with a token and an epoch

- **Status:** accepted
- **Date:** 2026-11-23

## Context

Agents crash, Rex servers restart and the Mac sleeps. A claim that lives until someone releases it would leave work hidden forever (Beads and beads_rust leave such claims to be cleared by hand). A plain timeout, on the other hand, punishes a Mac worker that slept past its lease although nobody else wanted the task. An independent review of the first design found that "renew if nobody claimed it since" could not be checked once the claim field was cleared, and that a task claimed and released by someone else in between would look unclaimed.

## Decision

- A claim is a lease: 15 minutes by default, renewed by `rex-agent` hooks and timers ([rex-agent integration](../rex-agent-integration.md)).
- Every claim carries a random **token**; renew, release, close and block of a claimed task must present it. A stale token is always "lease lost" (exit 4).
- Every claim increments the task's **`claim_epoch`**. When a claim ends, it moves to **`last_claim`** (agent, token, epoch) with how it **ended**: `expired` when the reaper or `musterd admin expire-all` (after a restore) ends it or a claim takes it over, `released` when it is released, closed, blocked or ended by `--force`. A block or close of a task nobody holds marks an expired `last_claim` released too, so an orchestrator's take-back also stops a holder whose lease had lapsed, and so does the holder's own release of a claim the reaper already ended.
- A holder may renew an **expired** claim only if its token matches `claim` or an expired `last_claim`, the epoch is unchanged, and the task is still claimable (a reopened blocker refuses it). A released token is dead.
- A new claim may take over an expired lease directly; the reaper (every 30 s) is a cleanup, not a gate.
- A repeated claim by the agent that already holds the task renews it and returns its existing token, even when its lease expired and wasn't reaped yet.
- An orchestrator or you may block or close (with any outcome, `done` included) a task another agent holds with `--force`, and may close a task nobody holds as `done` with it. The claim ends as released, the event records who forced it, and the holder gets "lease lost" on its next call.

The rules are `muster_core::decide_claim`, `check_holder`, `decide_renewal`, `decide_expiry` (the reaper), `decide_expire_all` (`musterd admin expire-all`) and `decide_holder_action` ([Concurrency](../concurrency.md#leases)). Each decision that changes `last_claim` carries its new value, including a takeover, a revive and an expiry, and the store writes it as given: no rule about `last_claim` lives in the store.

## Consequences

- No stale claims, and no wasted work after a short Mac sleep in the common case.
- Every state change that could affect a claim writes the task record, so SurrealDB's commit-time conflict detection settles races ([Concurrency](../concurrency.md)).
- A revive changes the status, so it writes a `revived` event; plain renewals write none.
- Tests must cover expiry, renewal after expiry, a released claim's dead token, a reaped token after a block or close and an `unblock` or `reopen`, an intervening claim and release, `--force`, and lost answers ([Testing](../testing.md)).
