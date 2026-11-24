# Concurrency and consistency

Every state change is one short transaction that writes the task record itself. SurrealDB's commit-time conflict check then makes claims atomic without locks. SurrealKV, the only on-disk engine in 4.0's standard binary (beside the in-memory one), runs transactions under snapshot isolation and refuses `SERIALIZABLE` outright, so the design never relies on serializable isolation.

## How a claim stays atomic

1. In one transaction, `musterd` reads the task and checks that it can be claimed (`muster_core::decide_claim`). The status must be `open`, or `in_progress` with an expired lease. The task must not be an epic, every blocker must be `closed`, and neither the task nor its parent may be deferred.
2. It writes `status = 'in_progress'` and a new `claim` (agent, token, epoch, claimed at, lease until), increments `claim_epoch`, bumps `rev`, and appends a `claimed` event. When it takes over an expired lease, the old claim moves to `last_claim` as expired and an `expired` event goes first. The claim decision carries the task's `last_claim` afterwards, the claim taken over or, for a fresh claim, the one it had, and the store writes it as given (`muster_core::ClaimDecision::Take`).
3. At commit, if another transaction committed a write to the same record after this one began, SurrealDB fails this commit with a conflict.
4. `musterd` retries under the single retry policy (Retries and timeouts, below). The retry sees the winner's claim and answers "already claimed by `mac:w-build-3`" (exit 3). `muster claim` with no id instead moves on to the next ready task, trying up to 5 before giving up (exit 5); when nothing is ready at all, it answers "not found: a ready task" (exit 2).
5. A claim from the agent that already holds the task renews it, as `renew` would, and returns its existing token. That holds for its own expired lease the reaper hasn't released yet too, which would otherwise be taken over and its token killed. A client whose answer was lost can then simply ask again.

Twenty agents racing for one task produce one winner and nineteen fast, correct refusals. That is requirement N1, tested in [Testing](testing.md). [Spike P0.5](spikes/p0-5.md) ran it through the Rust SDK against 4.0.1 on SurrealKV: **one winner in 400 of 400 races of 20**, 200 with the racers released before `begin` and 200 with every racer holding a snapshot that read `open` before anyone wrote; every loser's conflict came at commit, and its retry answered "already claimed" with the right holder.

## Write skew, and how each rule avoids it

Snapshot isolation lets two transactions each read a state the other is about to change, when they write different records. Every rule below is written so that the transactions that could break it write the same record.

| Rule | Risk under snapshot isolation | How it's made safe |
| --- | --- | --- |
| One claim per task | None: both claimers write the task | Conflict on the task record |
| A task isn't claimed while a blocker is open | `link a blocks b`, `create a --blocks b`, `reopen a` or `block a` commits while `b` is being claimed, and neither writes `b` | Linking and unlinking bump `rev` on both ends, and `create` adds its edges by the same rule. Reopening, blocking or deferring a task bumps `rev` on each direct dependant and child, so each conflicts with a claim of any of them. A task already in progress when a blocker reopens keeps its claim, and the orchestrator is told |
| A new edge meets a reopen | `link a blocks c`, `reopen a` and `claim c` all at once: the reopen reads `a`'s dependants without `c` | The link bumps both `a` and `c`, so it conflicts with the reopen (on `a`) and with the claim (on `c`) |
| No cycles in `blocks` or `parent_of` | `a->b` and `c->d` added at once close a cycle when `b->c` and `d->a` exist, even across projects | Every link change bumps one global record, `counter:graph`, so all link changes conflict and run one at a time. Links are rare, so this costs nothing. P0.5: **0 of 500** racing pairs committed a cycle with the bump, 500 of 500 without it |
| A duplicate keeps its edge | `close a --outcome duplicate` and `unlink a duplicates b` at once | Unlinking bumps `a`, so the two conflict; once `a` is closed as a duplicate, unlinking that edge is refused |
| Task numbers unique | Two creates read the same `next_number` | Both write the project record; one retries. The read, the increment and the `CREATE` go to the server as one query ([Data model](data-model.md)) |

## Leases

A claim is a lease of 15 minutes by default (`--lease`, from 1 second to 24 hours). The holder renews it with `muster renew`, which `rex-agent` runs from the worker's hooks on every turn, plus a timer while a turn runs long. Every claim carries a random `token`. Renewing, releasing, closing and blocking a claimed task must present it (`muster_core::decide_holder_action`), so a worker whose lease expired and was re-claimed can't close the new holder's task. That write fails with "lease lost" (exit 4). A stale token always gets exit 4, never a rule error (exit 1).

Without the token, an orchestrator or you can close (with any outcome, `done` included) or block a task another agent holds with `--force`, and `--force` also closes a task nobody holds as `done`, such as one whose worker died after its pull request merged. The claim ends as released, the event records who forced it, and the holder gets exit 4 on its next call. This is also how a task is taken back from a worker that hangs but still renews ([Lifecycle](lifecycle.md)).

A reaper in `musterd` runs every 30 seconds and releases expired claims, one transaction per task, so one conflict never undoes the whole pass. Each transaction reads the task again and decides with `muster_core::decide_expiry`, which skips a lease renewed or ended since the pass looked. An expiry sets `status` back to `open`, moves the claim to `last_claim` (agent, token, epoch, `ended: expired`), the value its decision carries, writes an `expired` event, and tells the orchestrator. A claim attempt can also take over an expired lease directly (step 1), so a slow reaper never hides work.

After a restore, `musterd admin expire-all` ends every claim, live leases too, since no lease survived the outage ([Backup](backup-and-recovery.md#restore), step 7). It decides with `muster_core::decide_expire_all`, which ends any claim a task holds whatever its lease, and keeps a task nobody holds as it is. Each claim ends exactly as an expiry by the reaper does, as **expired**, not released, so a worker still alive revives it by renewing if nobody claimed the task since; the event's actor is `admin`. Unlike the reaper, it runs in one transaction (`Store::expire_all`): its job is that no claim survives, so either every claim ends or none does, and it runs rarely, usually while `musterd` is stopped.

An expired lease can be renewed by its old holder, with its old token, if the task hasn't been claimed since (`muster_core::check_holder`):

- the token matches `claim`, or `last_claim` with `ended: expired`; a **released** claim is dead, whether its holder, `rex-agent`, a close, a block or `--force` released it. A block or close of a task nobody holds marks an expired `last_claim` released too, so a reaped holder can't revive the task after an `unblock` or `reopen`;
- the epoch is unchanged;
- the task can still be claimed: not closed, blocked or deferred, and every blocker closed. A holder whose blocker reopened while its lease was expired is refused, not revived, though a holder whose lease is still live keeps its claim.

Every claim that ends fills `last_claim`, so the token check decides almost every case; the epoch is a second guard. Every decision that changes `last_claim` (a claim, a revive, the reaper's, expire-all's, and every holder action's) carries its new value, and the store writes it as given, with no rule of its own. A token that matches neither `claim` nor `last_claim` is reported as "claimed since", since an older holder's token can't be told from a wrong one.

A renewal from `open` revives the claim: the task goes back to `in_progress` with the same token and epoch, `last_claim` is emptied, since its record is the live claim again (the value `muster_core::RenewDecision::Revive` carries), and a `revived` event is written, so the history and the notifier see it. Renewals that extend a live lease write no event. A holder whose lease the reaper ended can also close or block the task directly: the claim is revived and the action applied in one transaction. Its release succeeds and marks `last_claim` released, so its token is dead: when `rex-agent` releases a dead worker's claim, a renewal already in flight gets "lease lost" instead of reviving it. The release writes the task record, so it and that renewal conflict and one commits first: either the renewal revives the claim and the release then ends it, or the release commits and the renewal is refused. A release with a token that matches no claim is "lease lost" (exit 4).

This matters on the Mac. A worker paused by sleep wakes after its lease ran out, and usually it simply carries on. If another agent claimed the task in between, even one that has since released it, the token and epoch have moved and renewing fails with "lease lost".

P0.5 also checked the two `rev` rows: a claim against `link a blocks b` with `b`'s bump, and against `reopen a` with the dependants' bump, gave 0 of 500 non-serializable pairs each, against 500 of 500 for the controls without the bump. Each bump is load-bearing.

## How `muster-store` talks to SurrealDB

These rules come from P0.5 and its audit. They are `muster-store`'s contract with the SDK, stated on the `Store` trait too.

- **A conflict is a kind, not a message.** A commit conflict is `surrealdb::Error::query_details() == Some(&QueryError::TransactionConflict)` (wire code -32009). P0.5 saw it only from `commit()`, but 4.0.1 can also raise it inside the commit's admission (an index build's fence, a lapsed node heartbeat), so the retry keys on the kind wherever it appears and always retries the whole transaction, from `begin` to `commit`. No other error is retried as a conflict; `QueryError` is non-exhaustive.
- **Every statement is checked, and any error cancels.** A client-side transaction doesn't abort when a statement fails: later statements in the same call still run, and `commit()` keeps whatever succeeded (P0.5 shows a commit keeping half a write). So every `tx.query` result is checked with `.check()`, any statement error cancels the transaction (`tx.cancel()`), and the store never commits after one. Without this, a failed `ASSERT` on the task could commit the event written beside it.
- **Sessions.** `musterd` signs in once as the `musterd` database user with its password, and opens its working connection with the token it gets (`authenticate`). Each transaction runs on a `clone()` of that token session, about 0.3 ms. A `clone()` of a password session replays the password sign-in on every transaction: about 13 ms per `begin` on a quiet PC, more under load, and with password sessions claims missed N3 at 238 ms p95. The token lasts 1 hour (`DURATION FOR TOKEN 1h`, the default for a database user), so the store opens a new connection with a fresh token before then, and lets transactions already on the old one finish. It also detects expiry by kind, `NotAllowed(Auth(TokenExpired))` or `NotAllowed(Auth(SessionExpired))`, not by text, since a plain query on an expired session says "The session has expired". Re-authenticating the old connection doesn't help its clones, which replay the old token; and because the SDK replays the token when its WebSocket reconnects, a SurrealDB restart more than an hour after the sign-in fails the working connection the same way, and the same handler opens a new one.
- **Protected names.** Query parameters never use `$token`, `$auth`, `$session` or `$access`, which SurrealDB refuses to bind. The claim token binds as `$claim_token`.
- **Every table the store reads is defined.** A read of an undefined table is an error, not an empty result, so `0001` declares all thirteen ([Data model](data-model.md)).

**Measured** (P0.5, 20 workers over 100 tasks, each claim followed by a release): the conflict rate stays near 5.4% whatever the load, no history had a double claim, and claim latency was **38 to 43 ms at p95** on a loaded PC (13 ms at a load of 6 to 8), within N3's 100 ms, with token sessions.

## Retries and timeouts

- **One retry policy for every write.** `musterd` retries a commit conflict up to 3 times with jittered backoff, within 200 ms in all. A conflict that outlasts them is exit 5 (busy, safe to retry), sent with `Retry-After: 1`. The one exception, `claim` with no id, is described above. P0.5's 20-way races never needed more (0 busy in 8,000 race claims; 1 in 77,937 in the heaviest throughput run).
- **Idempotency is stored with the write.** Every write carries a client-chosen key (the `Idempotency-Key` header). The record's id is `request:[agent, key]`, so two agents, or two machines, never share one, and it holds a hash of the request's method, path, agent and body, and the response first sent: its status, content type and body. In the write's transaction, `musterd` first reads that record. A repeated key with the same hash gets the stored response back unchanged and writes nothing; the same key with a different request is refused (exit 1, HTTP 422). Two concurrent requests with one key both write the record, so one conflicts, and its retry finds the stored response. Because the record commits with the write, no crash can separate them. Records are kept 24 hours.
- **The CLI does the retrying.** A transport error or timeout is retried with the same key until the 3-second deadline (N7); only then does the CLI exit 6. When `rex-agent spawn --task` gets exit 6, it starts no worker. A later spawn for the task retries under the same worker name: if the claim did commit, asking again as the same agent returns the existing token (step 5); otherwise the lease expires on its own.
- **Reads run as `BEGIN READ ONLY` transactions,** so a bug in a read path can never write.

## Commit order, visibility and the clock

A commit's versionstamp is its place in commit order: P0.4 found no real-time order violation in about 64,000 commits, and the counter on a contended record never stepped back. Visibility doesn't follow that order. SurrealDB takes the stamp when a commit starts and shows the changes when it finishes, so a reader can see a higher stamp before a lower one. Nothing in Muster reads by stamp except the notifier (and the stream and event pages it serves), and it re-reads an overlap and drops the stamps it has delivered, so a late commit is still delivered ([ADR 0004](decisions/0004-notifications-from-the-change-feed.md)).

Stamps are the PC's wall clock, so they are only as monotonic as the clock. A step back while SurrealDB runs stalls writes until the clock catches up; a step back followed by a SurrealDB restart would mint stamps below ones already delivered. `musterd` therefore refuses writes (exit 5) while its clock is behind the newest stamp in the feed (`muster_core::check_clock`): it checks at startup, on every new store connection, and on every notifier poll, since the SDK reconnects through a SurrealDB restart without telling it. SurrealDB starts only after time sync. The residual risks are in the ADR's consequences.

## What clients see

All access goes through `musterd`. A read sees one snapshot of the database, never half a transaction. Client caches are allowed only for data that rarely changes, such as the project list, and expire after 60 seconds.
