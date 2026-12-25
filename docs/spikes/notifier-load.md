# P0.4's load test for the notifier (R4)

Measured on 2026-12-11 on the PC, against scratch servers, with `musterd` built `--release` from `main` at 77d72e2 ([issue #183](https://github.com/aacruzgon/muster/issues/183), Muster task `muster-43`). It is the R4 half of [P0.4's load test](p0-4.md) that [the roadmap](../roadmap.md#phase-0-spikes) left to the notifier: a restart with the clock behind the newest stamp, and the time from a commit's stamp to its notice on the PC's own disk, where SurrealKV syncs every commit. The tool is [`tests/latency/notifier.py`](../../tests/latency/notifier.py) ([Testing](../testing.md#the-notifier-under-load)).

**Verdicts.**

- **Into the inbox: exactly once, at every load measured.** In the six lag runs (81,918 notices) and the four clock runs (5,782), every audit found every notice the change feed's events called for, none invented and none repeated, and every answered write had its event in the feed.
- **Stamp to inbox: about a second at N4's peak.** The notice is written when the notifier's 1-second poll reads the commit; the 5-second batch window delays only the push. A notice reached its recipient's long poll at p99 1.09 s after its stamp at realistic scale and 1.41 s at N4's scale and peak rate (5 writes/s, during CI), and 4.0 s at four times that rate. A stamp became visible in the feed within 2.25 s in every lag run, and no change set ever became visible below one already seen. P0.4 saw up to 0.55 s on tmpfs; ADR 0004's overlap is 5 s.
- **Pushes: about 6 s at p95, 6.6 s at p99.** That is the batch window plus a poll, until a webhook hangs ([below](#a-hanging-webhook)).
- **`muster_notifier_lag_seconds` agrees.** Its count is the notices the run made from the feed (plus, twice, a few holder notices of claims a stopped run left). It is recorded once the notices' transaction commits, and its buckets match the long poll's at p50, p95 and p99 in every run ([below](#the-metric-against-the-measurement)).
- **A restart with the clock behind refuses writes until the clock passes the newest stamp, and loses nothing.** The clock stepped back 240 s with claims live, and SurrealDB was killed and restarted, either alone or with `musterd`. Writes were refused with exit 5 for 239.4 s, no commit got a stamp at or below the newest one before the step, and every notice reached its inbox once ([below](#a-restart-on-a-clock-that-is-behind)).
- **Memory in steady state is far under `musterd`'s limit.** `musterd` peaked at 65 MiB of its 752. SurrealDB sat at its 1,152 MiB with up to 186 MiB in swap at N4's scale, as [Operations](../operations.md#surrealdb-at-n4s-scale) already records. **After a burst it isn't:** the N4 seed's million writes left the notifier minutes behind, holding its whole backlog in memory. `musterd` hit its limit with 1.4 GB in swap, and notices were written up to 258 s after their commits and seen up to 272 s after ([below](#after-a-burst)).
- **Five findings, filed as issues and Muster tasks:**
  - the notifier holds its whole backlog in memory ([#236](https://github.com/aacruzgon/muster/issues/236), `muster-74`);
  - a hanging webhook delays every other recipient's pushes by up to the 10-second push timeout ([#219](https://github.com/aacruzgon/muster/issues/219), `muster-64`);
  - at N4's scale the reaper's `lease_expiring` scan is a table scan that misses its 2-second deadline on about 40% of passes ([#237](https://github.com/aacruzgon/muster/issues/237), `muster-75`);
  - `musterd` waits out systemd's 90-second stop timeout while a `GET /v1/stream` client is connected ([#216](https://github.com/aacruzgon/muster/issues/216), `muster-61`);
  - after a step back and a crash, the start's retry of owed pushes skips notices made on the clock that was ahead ([#220](https://github.com/aacruzgon/muster/issues/220), `muster-65`).

  A sixth, [#240](https://github.com/aacruzgon/muster/issues/240), was the tool's own artifact and is retracted ([below](#an-artifact-retracted)). [Operations](../operations.md#quiet-failures) said the lag was normally the batch window plus a poll; it is a poll, corrected there.

## Conditions

- **The PC:** AMD Ryzen 7 5800X (16 threads), 62 GiB, Debian 13 (kernel 6.12.118), ext4 on its internal NVMe (WD SN770, `WDS100T2B0C`), the disk the deployment's SurrealDB uses. SurrealDB `4.0.1 for linux on x86_64`; Python 3.13.5.
- **The servers,** made by `notifier.py up` under `~/m-p04-load` on that disk: SurrealDB started as `muster-surreal.service` starts it (its wrapper and credential, the capability flags, `surrealkv://...?sync=every&block_cache_capacity=134217728&max_memtable_size=67108864`), and `musterd` in `peer_check = "local"` on `127.0.0.1`, each in a transient user unit with the deployment's `MemoryMax=`: 1152M and 752M. Ports 25431 to 25453; nothing touched 7070, 8000 or the deployment's units, data or runtime directory. The migrate ran in a unit that saw an empty `/run/user/1000`, since a direct admin command refuses while the deployment's `musterd` holds its socket there.
- **The data:** realistic scale, four projects of 500 tasks made by `latency.py seed` (Gate 1's trial projects, 4,180 writes); N4's scale, 50 projects of 10,000 tasks by the same seed, 1,049,750 writes with 16 workers, which took 116 minutes because it was paused while CI jobs ran, 4.8 GB on disk.
- **The load** ([Testing](../testing.md#the-notifier-under-load)): N4's 20 agents, 12 writers and 8 watchers. Each writer cycles tasks of its own in one project (create, claim, a note on a task another writer holds, block, unblock, claim, close), at the run's rate in all with exponential gaps, and holds two claims all run, renewed every 4 minutes, on which the others' notes make holder notices. The watchers subscribe to every project's `ready`, `blocked`, `closed`, `expired` and `claimed`; four are pushed to a `muster` webhook stub on loopback that answers at once, and in the hanging runs one more to a stub that holds each request 30 s. 1 write a second is a realistic pace for this deployment, 5 is N4's peak, 20 four times it.
- **CI.** The realistic runs at 1 write/s ran with no CI job (`Runner.Worker`) or cargo build on the PC (load 0.0 to 1.7). Every later run overlapped Muster's own CI on other branches, as the tool's probes and `gh run list` recorded (load 3 to 32; `MemAvailable` never under 50 GB, and the host's swap grew by at most 78 MiB in a run, in the N4 runs, where the scratch SurrealDB swapped). The orchestrator asked for them to go ahead at low priority: the clients under `nice -n 10 ionice -c2 -n7`, and the scratch units' processes reniced to 10. A run under CI that meets its target counts, as a worse case than a quiet one.

## Stamp to visible

Seconds from a commit's versionstamp (`unix_ms << 16`, taken when the commit starts) to each sight, p50 / p95 / p99 / max. "Feed" is the change set's first sight on `GET /v1/stream`, which polls the feed every second as the notifier does; "inbox row" is the notice's `created_at`; "inbox" is the notice's arrival at a long poll (`GET /v1/inbox?wait=10s`); "write to inbox" starts instead at the write's HTTP answer; "push" is the batch's arrival at the healthy stub.

| Run | CI | Events (change sets) | Notices | Feed | Inbox row | Inbox | Write to inbox | Push |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Realistic, 1 w/s, 300 s | none | 373 (338) | 2,178 | 0.59 / 0.94 / 1.00 / 1.00 | 0.54 / 0.92 / 0.98 / 1.00 | 0.57 / 1.02 / 1.09 / 1.10 | 0.56 / 1.01 / 1.08 / 1.10 | 3.90 / 5.96 / 6.68 / 6.96 |
| Realistic, 5 w/s, 300 s | load 4–23 | 1,647 (1,452) | 9,274 | 0.53 / 0.96 / 1.00 / 1.01 | 0.49 / 0.92 / 0.98 / 1.00 | 0.64 / 0.99 / 1.09 / 1.27 | 0.63 / 0.99 / 1.09 / 1.27 | 3.40 / 5.91 / 6.23 / 6.57 |
| N4, 5 w/s, 600 s | load 8–32 | 3,325 (2,922) | 18,945 | 0.53 / 1.00 / 1.18 / 1.62 | 0.48 / 0.94 / 0.99 / 1.97 | 0.64 / 1.05 / 1.41 / 2.10 | 0.63 / 1.05 / 1.41 / 2.10 | 3.40 / 6.11 / 6.56 / 7.18 |
| N4, 20 w/s, 300 s | load 11–26 | 6,534 (5,729) | 30,871 | 0.53 / 0.98 / 1.02 / 2.25 | 0.57 / 1.86 / 2.92 / 4.36 | 0.86 / 3.11 / 4.00 / 4.45 | 0.85 / 3.11 / 3.96 / 4.44 | 4.11 / 7.72 / 9.62 / 11.48 |

- **The inbox is a poll away.** The notifier reads the feed every second and writes a change set's notices at once, so a stamp's notice is in the inbox within one poll plus the write, under 1.1 s at p99 at every load. The batch window, 5 seconds, applies to pushes only.
- **Scale barely changes it; rate does.** At N4's scale and peak the inbox's p99 went from 1.09 to 1.41 s, with CI running and SurrealDB at its memory limit. At four times the peak the notifier still kept up, with no backlog, but each poll had more to handle, one change set at a time, and the p99 rose to 4.0 s.
- **The feed never showed a late stamp.** No change set became visible below a stamp already seen, in the six lag runs. P0.4 saw one in 6 of 11 runs at 8 to 32 writers hammering the server without pause; here the writes were paced, at most 20 a second, through `musterd`. The overlap was never needed, and the most any stamp took to become visible was 2.25 s against its 5 s.
- **`ready` follows the task, not the commit.** `ready` is worked out from the task as the notifier reads it ([`ready_task`](../../crates/musterd/src/notifier.rs)), so a task that its writer claimed before the next poll got none: from a quarter of the creates and unblocks at 1 write/s to 70% at 20 writes/s, every one followed by its claim or block within the audit's 3-second grace. Every other one reached all 8 watchers. That is the design (`muster ready` is the source of truth), and the audit checks it rather than calling it a loss.

### The metric against the measurement

`muster_notifier_lag_seconds` was read from `/metrics` before and after each run.

| Run | Metric count | Notices from the feed | ≤ 1 s: metric / `created_at` / long poll | ≤ 2.5 s: metric / long poll | p50, p95, p99 bucket: metric / long poll |
| --- | --- | --- | --- | --- | --- |
| Realistic, 1 w/s | 2,178 | 2,178 | 94.4% / 100.0% / — | 100.0% / — | 1, 2.5, 2.5 / 1, 2.5, 2.5 |
| Realistic, 1 w/s, hanging webhook | 2,186 | 2,186 | 98.9% / 100.0% / — | 100.0% / — | 1, 1, 2.5 / 1, 1, 2.5 |
| Realistic, 5 w/s | 9,274 | 9,274 | 96.4% / 100.0% / 95.8% | 100.0% / 100.0% | 1, 1, 2.5 / 1, 1, 2.5 |
| N4, 5 w/s | 18,969 | 18,945 | 92.7% / 99.5% / 91.2% | 100.0% / 100.0% | 1, 2.5, 2.5 / 1, 2.5, 2.5 |
| N4, 5 w/s, hanging webhook | 18,471 | 18,464 | 90.1% / 97.7% / 89.0% | 99.5% / 99.5% | 1, 2.5, 2.5 / 1, 2.5, 2.5 |
| N4, 20 w/s | 30,871 | 30,871 | 68.7% / 87.4% / 67.6% | 91.5% / 91.3% | 1, 5, 5 / 1, 5, 5 |

For the first two runs the tool recorded the long poll's bucket quantiles but not its bucket counts.

Its count is every notice the notifier wrote from the feed during the run. In the two N4 runs at 5 writes/s it is 24 and 7 more than the run's own: holder `expired` notices for the claims of the stopped run ([below](#after-a-burst)), sent to agents whose inboxes these runs don't read. The metric is taken after the notices' transaction commits, so it falls between their `created_at` and their sight by long poll, and in every run it lands in the same bucket as the long poll at p50, p95 and p99. The buckets are coarse (the first edge is 1 s, and `notifier_lag`'s p95 edge is 15 s), so the agreement can't be checked any finer.

## A hanging webhook

One watcher's push target held each request 30 s, past `musterd`'s 10-second push timeout. The inbox didn't notice: notices reached inboxes as fast as without it. Pushes to the healthy stub did:

| Run | Pushes to the healthy stub | p50 / p95 / p99 / max | Batches it got | `hang`'s outcomes | Inbox p99 |
| --- | --- | --- | --- | --- | --- |
| Realistic, 1 w/s | 1,068 | 3.90 / 5.96 / 6.68 / 6.96 | 176 | — | 1.09 |
| Realistic, 1 w/s, one webhook hanging | 1,072 | 5.19 / 9.44 / 10.07 / 10.11 | 124 | 31 timeout | 1.01 |
| N4, 5 w/s | 9,268 | 3.40 / 6.11 / 6.56 / 7.18 | 400 | — | 1.41 |
| N4, 5 w/s, one webhook hanging | 9,028 | 5.67 / 10.39 / 11.20 / 12.88 | 240 | 60 timeout | 1.87 |

The notifier starts a batch's pushes only when the last batch's have all ended (`flush_if_due` waits for `pushing.is_empty()`), so a target that accepts the connection and never answers holds every recipient's next push until its timeout, every batch: the healthy stub got 30 to 40% fewer batches, each later. Nothing was lost, and nothing was pushed twice. Filed as [#219](https://github.com/aacruzgon/muster/issues/219) (`muster-64`), with a fix that keeps the cursor rule. A target that refuses at once (connection refused, the Mac asleep) costs nothing.

## A restart on a clock that is behind

The clock scenario (`notifier.py clock`) on fresh stacks of four new projects, started under libfaketime 240 s ahead: 45 s of load at 2 writes a second with claims live, then the clock stepped back to the real one for both processes at once (the timestamp file libfaketime rereads each second), 5 s more, then SurrealDB killed (`SIGKILL`) and started again, behind its newest stamp by about 235 s, and writes kept going until the clock passed it, then 60 s more.

| | SurrealDB alone restarted (`musterd` up) | Both restarted (`musterd` killed) |
| --- | --- | --- |
| The guard saw the clock behind | 0.5 s after the step, by `musterd`'s reading: "refusing writes until it passes it", by 3 min 58 s | at the new `musterd`'s first reading, 1.4 s after the kill (6.4 s after the step): "writes must wait", by 3 min 52 s |
| Writes answered after the step | exit 5: 5,701; then accepted | exit 5: 5,643; exit 6: 14 (while `musterd` was down); then accepted |
| First write accepted | 239.5 s after the step | 239.4 s after the step |
| The clock passed the newest stamp | 238.8 s after the step | 238.8 s after the step |
| `/readyz` | 503 until 239.0 s after the step | 503 or down until 239.0 s after the step |
| Change sets after the step at or below the newest stamp before it | 0 | 0 |
| Events, notices; missing, invented, repeated | 278, 1,598; 0, 0, 0 | 278, 1,582; 0, 0, 0 |
| Holders' renewals refused for good (exit 4) | 0 | 0 |

- **Between the step and the kill.** libfaketime rereads its file each second, so the two processes stepped up to a second apart. In both runs SurrealDB then refused `musterd`'s session token, whose times were now ahead of its clock ("the database refused the session's token ... signing in again"), and `musterd` signed in again. In the run that killed both, SurrealDB's clock stepped first: the old `musterd`'s next write ran out of its 2-second deadline (SurrealDB holds commits while its clock is behind its last stamp, [ADR 0004](../decisions/0004-notifications-from-the-change-feed.md)), its reads then failed as "database unavailable", and its guard kept its last verdict until the kill 5 s after the step. Nothing committed meanwhile below the newest stamp: the one write accepted after the step (four in the other run) came before SurrealDB's clock stepped, with a stamp above it.
- **The guard holds both ways.** With `musterd` left running, SurrealDB's restart was a reconnect the SDK made by itself, which no startup check sees. `musterd`'s clock guard, which reads the feed every second ([ADR 0004](../decisions/0004-notifications-from-the-change-feed.md), 2026-12-10), had already seen its clock behind the newest stamp and kept refusing. With both restarted, the new `musterd`'s first reading refused. Writes were accepted 0.6 to 0.7 s after the clock passed the stamp, within one reading. A repeat of the run with both restarted gave the same: refused for 241.5 s, nothing below the stamp, every notice once. So did a 90-s step: refused for 91.5 s.
- **Claims live through it.** Each writer's two held claims, 15-minute leases, were renewed after the guard released writes, and their holders got the notes the others added afterwards.
- **What it can't show:** a forward step larger than the overlap, which the guard can't see by design ([ADR 0004](../decisions/0004-notifications-from-the-change-feed.md)); the step here was taken by a file both processes reread every second, so they stepped within a second of each other.

### Owed pushes after a step back

The runs that killed `musterd` left notices owed to the healthy webhook that were never pushed: 32 of 776 and 12 of 772 in the two 240-s runs, and none in the run that restarted SurrealDB alone. A third run, 90 s ahead, named them: 20 of 504, five per watcher pushed to the stub, all made by the old `musterd` in its last batch window before the kill, with `created_at` from 20:42:52.8 to 20:42:56.8 on the clock that was ahead, while the new `musterd` started at 20:41:32 real time. A starting notifier pushes again only the owed notices made before it started (`retry_owed` keeps `created_at < started`), so these looked newer than the start and were skipped. They stay in the inbox and owed, and a later start, once its clock has passed them, pushes them within the 5 tries and the day. It takes a step back and a crash within a batch window. Filed as [#220](https://github.com/aacruzgon/muster/issues/220) (`muster-65`), with a fix that doesn't follow the wall clock; the retry now takes the owed notices numbered below `counter:notices` as it read it at the start.

### The first attempt, and why `musterd` was killed

The first clock run (offset 90 s) restarted `musterd` with `systemctl --user stop`. With the tool's `GET /v1/stream` reader connected, `musterd` didn't exit on SIGTERM: axum's graceful shutdown waits for every request to end, and an SSE stream never does, so systemd waited its full 90-second stop timeout and sent SIGKILL. By then the clock had passed the stamp, and the new `musterd` found nothing to refuse. Measured alone: a stop took 0.01 s with no client and 90.1 s with one `curl -N .../v1/stream`. Every deploy and restart pays this while any agent runs `muster watch`. Filed as [#216](https://github.com/aacruzgon/muster/issues/216) (`muster-61`); the clock runs above kill `musterd` instead, as a crash would.

## Memory

Peaks over each run, MiB, from each unit's cgroup sampled every second (`current`, `anon`, `memory.peak`), under the deployment's limits: SurrealDB `MemoryMax=1152M`, `musterd` `MemoryMax=752M`.

| Run | SurrealDB: `memory.current` peak / `anon` / swap | `musterd`: `memory.current` peak / `anon` / swap |
| --- | --- | --- |
| Realistic, 1 w/s | 420 / 297 / 0 | 44 / 43 / 0 |
| Realistic, 1 w/s, hanging webhook | 443 / 304 / 0 | 50 / 49 / 0 |
| Realistic, 5 w/s | 415 / 266 / 0 | 58 / 57 / 0 |
| N4, 5 w/s | 1,152 / 695 / 130 | 56 / 53 / 0 |
| N4, 5 w/s, hanging webhook | 1,152 / 783 / 186 | 65 / 62 / 0 |
| N4, 20 w/s | 1,152 / 655 / 0 | 57 / 56 / 0 |
| N4, 5 w/s, right after the seed ([below](#after-a-burst)) | 1,152 / 797 / 183 | **752 / 736 / 1,378** |

- **`musterd` in steady state** used under 70 MiB, a tenth of its limit, whatever the rate or scale.
- **SurrealDB at N4's scale** sat at its limit, with the kernel holding it there by reclaiming page cache and swapping up to 186 MiB. That is N4's data, not the notifier: [Operations](../operations.md#surrealdb-at-n4s-scale) records the same under N4's mixed reads. At realistic scale it used 420 to 443 MiB.
- The host never came near trouble: `MemAvailable` stayed over 50 GB, and the host's swap grew by at most 78 MiB in a run (in the N4 runs, where the scratch SurrealDB swapped; not at all at realistic scale), far under the tool's 512 MiB guard.

### After a burst

The first N4 run started straight after the seed. `latency.py seed` had written N4's 1,049,750 writes through `musterd` at 120 to 640 writes/s, with nobody subscribed. The notifier handles change sets one at a time and reads the store for each: `ready_task` for every create, even with no subscriber. So it fell behind the seed. Its `poll` reads every page from the overlap to the end into one `Vec` before handling any of them, so each poll held the whole backlog, every task's full record, in memory:

- `musterd` reached its 752 MiB limit, with **1.64 GB in swap** at the peak (`memory.swap.peak`). It stayed at the limit with 1.3 GB in swap after the notifier had caught up, until it was restarted.
- The run's notices were written to their inboxes at p95 219 s and at most **258 s** after their stamps, and seen by long poll at p95 248 s and at most 272 s after. The audit found 1,072 notices still unwritten when it read the inboxes (they were late, not lost).
- The 8 watchers, subscribed to every project as the backlog drained, got 46,000 notices about the seed's tasks: a subscription is read when a change set is handled, not when it committed.

`musterd` was then restarted and the N4 runs above were run fresh. Filed as [#236](https://github.com/aacruzgon/muster/issues/236) (`muster-74`): handle the feed page by page, and work out `ready` only for a subscription that names it. A burst like this comes with `muster import` (Phase 4), a bulk script, or writes that go on while the notifier can't keep up.

A re-measure on the code of #884 (GitHub #260, `muster-93`), twice: the first on the Mac, which is slow to write, and the second on the PC at N4's kind of rate. The notifier now handles each page of change sets in turn and keeps what it read of a task's history.

**On the Mac**, with a scratch SurrealDB 4.0.1 in memory and a debug build, writers going as fast as the store takes them, with the notifier following. The writers reached only 55 to 117 writes/s, below N4's 120 to 640, so they never outran the notifier. This is a result at a low rate, not a floor of what the PC does:

| Writes | Writers' rate | Notifier | Last notice after the last write |
| --- | --- | --- | --- |
| 3,000 creates, no subscriber | 103/s | kept pace | 0.8 s |
| 3,000 creates, a `ready` subscriber | 117/s | kept pace | 1.9 s |
| 100 claimed tasks and 4,000 notes | 55/s | kept pace | 1.0 s |

And the same writes before the notifier starts, a backlog it then drains: 2,200 change sets (100 tasks, 2,000 notes) in 8.8 s, 250/s, while writing them took 20.7 s; 6,040 (20 tasks, 6,000 notes, 300 on each task's history) in 53 s, 113/s, against 103 s of writing. At those rates the notifier drained faster than the Mac wrote.

**On the PC, a burst is still left behind** (the audit of PR #910). `musterd` built `--release` and SurrealDB 4.0.1 on SurrealKV with `sync=every`, under the deployment's memory limits, on scratch ports at nice 19; `latency.py seed` wrote the load, and one agent noted a task another agent held every 2 s, so each notice's `created_at` minus the note's answer is the lag. CI and other builds shared the PC (load 11 to 41, median 21).

| Seed | Writes/s | Lag during the seed | Last notice after the last write |
| --- | --- | --- | --- |
| 16 workers, 50 projects of 2,000 tasks (a fifth of N4), 184,715 writes in 767 s | 241 (100 to 369 by minute) | 54 s after 1 minute, 527 s after 11 | **1,533 s** |
| 4 workers, 4 projects of 1,500 tasks, 12,628 writes in 83 s | 152 | 15.5 s after 1 minute | **26.5 s** |

- It fell behind at once: in the first minute the seed wrote 357/s and the notifier handled 89/s. The backlog peaked at about 134,000 change sets.
- It drained once the writers stopped, at 40 to 340/s, slowest when other jobs loaded the machine. All 370 probe notices arrived. `musterd` peaked at 253 MiB, so memory is no longer the trouble that #236 found.
- The large seed stopped at about 88% of its writes, when a 2 s database stall refused one close. N4's million writes were not run.
- Where to look, from reading and not profiled: the notifier handles change sets one at a time. Each `created` reads the task and its links (`ready_task`) even when nobody subscribes to `ready` (#236 proposed working that out only for a subscription that names it), each `closed` reads the links too, and while catching up it goes back over the 5 s overlap after each 1 s of stamps, so at a steady rate it reads each change set about six times.

So #884 did not fix #260: the notifier handled 89 change sets a second in the first minute on the PC, and a seed that writes faster leaves a backlog, which took 26.5 s to drain after the small seed and 25 minutes after the large one. The next section is the fix. At a paced load on the same code, `notifier.py run` measured the stamp to a push at p99 6.19 s at 5 writes/s and 7.02 s at 20.

### After a burst, with readiness read only for who hears it

Measured on 2026-12-24 on the PC, for [#260](https://github.com/aacruzgon/muster/issues/260), on the audit's setup: `musterd` built `--release`, SurrealDB 4.0.1 on SurrealKV with `sync=every` under the deployment's memory limits, everything at nice 19, `latency.py seed` for the load and the same probe for the lag. Each run had a new database.

**Where the time went.** Timers in the notifier, over a seed of 16 projects of 500 tasks with nobody subscribed, put 96% of it in two kinds of read, one change set at a time: for each `created`, the task and its links, to see whether it was ready (2 to 8 ms); for each `closed`, its links, and the task's history, to see who held it when its report became a note (9 to 25 ms). Nobody was subscribed to `ready`, so the readiness was read for no one. The feed itself, with the overlap read about six times over, took 3%, so the overlap's rule stays as it is.

**What changed.** Whether a task is ready is read only when a live subscription would hear of it, and for 8 change sets at once. A note's holder comes from its own commit's last event that sets or ends the claim, when there is one, not from the history. A change set's notices are written in the same single transaction, but in 3 requests, not up to 3 a notice: told to 8 subscribers, 18 ms at p50 rather than 40 (150 writes of each, in turn on one database). Who is told, once and in what order, is unchanged.

| Seed | Code | Writes/s | Host load, median | Longest lag of a probe's notice | Last notice after the last write |
| --- | --- | --- | --- | --- | --- |
| 4 workers, 4 projects of 1,500 tasks | before | 100 | 19 | 68.4 s | 52.7 s |
| | after | 142 | 13 | 0.98 s | **0.8 s** |
| 16 workers, 16 projects of 500 tasks | before, with the timers | 296 | 15 | 129 s | 121.6 s |
| | after (without the change to the write) | 286 | 13 | 0.95 s | **0.2 s** |
| 16 workers, 50 projects of 2,000 tasks | before ([above](#after-a-burst), cut short at 184,715 writes) | 241 | 21 | not kept (527 s after 11 minutes) | 1,533 s |
| | after, all 193,521 writes | 291 | 12 | 4.0 s | **0.1 s** |
| 16 workers, 16 projects of 250 tasks, 8 agents subscribed to all five kinds everywhere | before | 414 | 3 | 69.3 s | 66.9 s |
| | after | 412 | 3 | 30.6 s | **26.6 s** |

- **With nobody subscribed the notifier keeps pace** with the fastest writes seen, 534 a second over the large seed's first 49 s. The backlog peaked at 1,925 change sets, not 134,000, and `musterd` at 222 MiB.
- **With 8 agents subscribed to the five task kinds everywhere, a burst at 80 times N4's peak still outruns it.** Each change set is then up to 8 notices in a transaction of its own, with its own synced commit: the write is most of the time that is left. It handled 127 change sets a second once the writers had stopped, against 53 to 60 before. Writing several change sets' notices in one transaction would halve what each takes (9 ms, 8 at a time), but a failed write would then hold back up to 8 change sets' notices instead of one. The user decided on 2026-12-24 to leave it: 127 a second is 25 times N4's peak.
- **Exactly once holds.** `notifier.py run` with 12 writers and 8 subscribers for 60 s passed its audit at 20 writes/s and at 60: 6,429 and 16,852 notices, none missing, invented or repeated, in their inboxes at p99 0.95 and 0.96 s after the stamp, and pushed at p99 6.0 and 6.1 s.

### The reaper at N4's scale

Throughout the N4 runs, the reaper's pass ran out of the store's 2-second deadline on about 40% of passes ("a transaction ran out of time", then "the reaper's pass failed"): 10 of about 26 in the 13 minutes after `musterd` started fresh. Its `lease_expiring` scan (R4's `warn_leases`) reads the held tasks through `Store::tasks` with only a status. That is `TASKS_EVERYWHERE`, whose `(array::len($statuses) = 0 OR status IN $statuses)` SurrealDB 4.0.1 can't serve from an index: `EXPLAIN` shows a table scan, 1.38 to 1.53 s over 502,000 tasks run alone, against 2.3 ms for `status = 'in_progress'`. Filed as [#237](https://github.com/aacruzgon/muster/issues/237) (`muster-75`). Expiries still happen, since `expire_leases` commits first, but a failed pass sends no `lease_expiring` and records no successful pass for `muster doctor`.

### An artifact, retracted

A first realistic run at 5 writes/s and a first N4 run at 20 writes/s reported change sets visible "late", up to 4,990 ms below a newer stamp and 6.6 s after their own. They were the tool's own doing. A stream reader that starts at the clock reaches back one overlap on its second read, so it picked up commits made just before it started: the previous run's teardown, and a restart's expiries. The realistic run's audit also expected `expired` notices for expiries the reaper made 5 s before the watchers subscribed. [#240](https://github.com/aacruzgon/muster/issues/240) was filed on the first reading and retracted. The tool now leaves out change sets stamped before its reader started, and requires notices only for events after the watchers subscribed. Both runs were repeated, and the repeats are in the tables above.

## Against the targets

| Target | Result |
| --- | --- |
| Stamp to inbox, p50 / p95 / p99 | realistic: 0.57 / 1.02 / 1.09 s (1 w/s), 0.64 / 0.99 / 1.09 s (5 w/s); N4: 0.64 / 1.05 / 1.41 s (5 w/s), 0.86 / 3.11 / 4.00 s (20 w/s); stamp to push about 6 s at p95. **After a burst, up to 258 s** ([#236](https://github.com/aacruzgon/muster/issues/236)) |
| `muster_notifier_lag_seconds` agrees | yes: the same count, and the same buckets as the long poll |
| Clock behind at restart: writes refused until the clock passes the newest stamp | yes, with SurrealDB restarted alone and with both: 239.4 s for a 240 s step |
| Exactly once into the inbox, no loss, no duplicates, claims live | yes, in every run |
| A slow or hanging webhook doesn't stall the others | **no** for pushes: up to 10 s each batch ([#219](https://github.com/aacruzgon/muster/issues/219)). Yes for inboxes |
| Memory under the live limits | `musterd`: yes in steady state, under 70 MiB; **no after a burst**, 752 MiB with 1.4 GB in swap ([#236](https://github.com/aacruzgon/muster/issues/236)). SurrealDB: at its limit at N4's scale, partly on swap, as already recorded |

## How to run it again

On the PC, from a checkout of the commit measured, with `musterd` built `--release`:

```sh
D=~/notifier-load; mkdir -p $D && cd $D
apt download libfaketime && dpkg -x libfaketime_*.deb faketime   # no root needed
H="python3 -I $REPO/tests/latency/notifier.py"
$H up --dir small --musterd $REPO/target/release/musterd --surreal-port 25431 --port 25432 --stub-port 25433
python3 -I $REPO/tests/latency/latency.py seed --server http://127.0.0.1:25432 --token small/cfg/pc.token \
  --machine pc --prefix tp --projects 4 --tasks 500 --workers 4
T="--project tp01 --project tp02 --project tp03 --project tp04"
$H run --dir small --run-id r1 --label "realistic, 1 w/s" $T --rate 1 --duration 300
$H run --dir small --run-id r2 --label "realistic, 1 w/s, hanging webhook" $T --rate 1 --duration 300 --hang
$H run --dir small --run-id r3 --label "realistic, 5 w/s" $T --rate 5 --duration 300
$H down --dir small
LIB=$D/faketime/usr/lib/x86_64-linux-gnu/faketime/libfaketimeMT.so.1
for r in surreal both; do
  $H up --dir clock-$r --unit nl-clock-$r --musterd $REPO/target/release/musterd --surreal-port 25441 \
    --port 25442 --stub-port 25443 --faketime 240 --faketime-lib $LIB
  $H clock --dir clock-$r --run-id c-$r --before 45 --after 60 --rate 2 --restart $r
  $H down --dir clock-$r
done
$H up --dir n4 --musterd $REPO/target/release/musterd --surreal-port 25451 --port 25452 --stub-port 25453
nice -n 10 python3 -I $REPO/tests/latency/latency.py seed --server http://127.0.0.1:25452 \
  --token n4/cfg/pc.token --machine pc --prefix lt --projects 50 --tasks 10000 --workers 16
P=""; for i in 01 05 09 13 17 21 25 29 33 37 41 45; do P="$P --project lt$i"; done
$H run --dir n4 --run-id n1 --label "N4, 5 w/s" $P --rate 5 --duration 600
$H run --dir n4 --run-id n2 --label "N4, 5 w/s, hanging webhook" $P --rate 5 --duration 600 --hang
$H run --dir n4 --run-id n3 --label "N4, 20 w/s" $P --rate 20 --duration 300
$H down --dir n4
```

Each run appends its summary to `notifier-load.jsonl`, which `notifier.py report` prints again. The scratch directories were deleted afterwards.
