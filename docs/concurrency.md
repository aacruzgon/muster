# Concurrency and consistency

Every state change is one short transaction that writes the task record itself. SurrealDB's commit-time conflict check then makes claims atomic without locks. SurrealKV, 4.0's only on-disk engine, runs transactions under snapshot isolation and refuses `SERIALIZABLE` outright, so the design never relies on serializable isolation.

## How a claim stays atomic

1. In one transaction, `musterd` reads the task and checks that it can be claimed. The status must be `open`, or `in_progress` with an expired lease. Every blocker must be `closed`, and neither the task nor its parent may be deferred.
2. It writes `status = 'in_progress'` and a new `claim` (agent, token, epoch, claimed at, lease until), increments `claim_epoch`, bumps `rev`, and appends a `claimed` event. When it takes over an expired lease, an `expired` event goes first.
3. At commit, if another transaction committed a write to the same record after this one began, SurrealDB fails this commit with a conflict.
4. `musterd` retries under the single retry policy (Retries and timeouts, below). The retry sees the winner's claim and answers "already claimed by `mac:w-build-3`" (exit 3). `muster claim` with no id instead moves on to the next ready task, trying up to 5 before giving up (exit 5).
5. A claim from the agent that already holds the task returns its existing token. A client whose answer was lost can then simply ask again.

Twenty agents racing for one task produce one winner and nineteen fast, correct refusals. That is requirement N1, tested in [Testing](testing.md).

## Write skew, and how each rule avoids it

Snapshot isolation lets two transactions each read a state the other is about to change, when they write different records. Every rule below is written so that the transactions that could break it write the same record.

| Rule | Risk under snapshot isolation | How it's made safe |
| --- | --- | --- |
| One claim per task | None: both claimers write the task | Conflict on the task record |
| A task isn't claimed while a blocker is open | `link a blocks b`, `reopen a` or `block a` commits while `b` is being claimed, and neither writes `b` | Linking and unlinking bump `b`'s `rev`. Reopening, blocking or deferring a task bumps `rev` on each direct dependant and child, so each conflicts with a claim of any of them. A task already in progress when a blocker reopens keeps its claim, and the orchestrator is told |
| No cycles in `blocks` or `parent_of` | `a->b` and `c->d` added at once close a cycle when `b->c` and `d->a` exist, even across projects | Every link change bumps one global record, `counter:graph`, so all link changes conflict and run one at a time. Links are rare, so this costs nothing |
| Per-project limit on tasks in progress (optional) | Two claims of different tasks both see room for one more | Each claim bumps a separate counter record, `counter:inprog_<project>`, kept apart from the project record so creates and links don't contend with claims |
| Task numbers unique | Two creates read the same `next_seq` | Both write the project record; one retries |

## Leases

A claim is a lease of 15 minutes by default (`--lease`). The holder renews it with `muster renew`, which `rex-agent` runs from the worker's hooks on every turn, plus a timer while a turn runs long. Every claim carries a random `token`. Renewing, releasing or closing must present it, so a worker whose lease expired and was re-claimed can't close the new holder's task. That write fails with "lease lost" (exit code 4).

A reaper in `musterd` runs every 30 seconds and releases expired claims. It sets `status` back to `open`, moves the claim to `last_claim` (agent, token, epoch), writes an `expired` event, and tells the orchestrator. A claim attempt can also take over an expired lease directly (step 1), so a slow reaper never hides work.

An expired lease can be renewed by its old holder, with its old token, if the task hasn't been claimed since. Every claim increments the task's `claim_epoch`, so "not claimed since" can be checked exactly:

- the token matches `claim` or `last_claim`;
- the epoch is unchanged;
- the task can still be claimed: not closed, blocked or deferred, and every blocker closed.

This matters on the Mac. A worker paused by sleep wakes after its lease ran out, and usually it simply carries on. If another agent claimed the task in between, even one that has since released it, the epoch has moved and renewing fails with "lease lost".

## Retries and timeouts

- **One retry policy for every write.** `musterd` retries a commit conflict up to 3 times with jittered backoff, within 200 ms in all. A conflict that outlasts them is exit 5 (busy, safe to retry). The one exception, `claim` with no id, is described above.
- **Idempotency is stored with the write.** Every write carries a client-chosen key. In the same transaction as the write, `musterd` stores a `request` record holding the machine, the key, a hash of the request and the response, kept for 24 hours. A repeated key with the same body returns the stored response. The same key with a different body is refused (exit 1). Because the record commits with the write, no crash can separate them.
- **The CLI does the retrying.** A transport error or timeout is retried with the same key until the 3-second deadline (N7); only then does the CLI exit 6. When `rex-agent spawn --task` gets exit 6, it starts no worker. If the claim did commit, asking again as the same agent returns the existing token (step 5); otherwise the lease expires on its own.
- **Reads run as `BEGIN READ ONLY` transactions,** so a bug in a read path can never write.

## What clients see

All access goes through `musterd`. A read sees one snapshot of the database, never half a transaction. Client caches are allowed only for data that rarely changes, such as the project list, and expire after 60 seconds.
