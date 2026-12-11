# P0.4's load test for the notifier (R4)

Measured on 2026-12-11 on the PC, against scratch servers, with `musterd` built `--release` from `main` at 77d72e2 ([issue #183](https://github.com/aacruzgon/muster/issues/183), Muster task `muster-43`). It is the R4 half of [P0.4's load test](p0-4.md) that [the roadmap](../roadmap.md#phase-0-spikes) left to the notifier: a restart with the clock behind the newest stamp, and the time from a commit's stamp to its notice on the PC's own disk, where SurrealKV syncs every commit. The tool is [`tests/latency/notifier.py`](../../tests/latency/notifier.py) ([Testing](../testing.md#the-notifier-under-load)).

**Verdicts.**

- **Into the inbox: exactly once, at every load.** Every run's audit found every notice the change feed's events called for, none invented and none repeated, across __TOTAL_NOTICES__ notices, and every answered write had its event in the feed. No change set became visible below a stamp already seen in any lag run.
- **Stamp to inbox: under a second at p99, at both scales.** The notice is written when the notifier's 1-second poll reads the commit, and the 5-second batch window delays only the push. A commit's notice was in its recipient's inbox, seen by a long poll, at p99 __P99_SEEN_RANGE__ s after its stamp; a stamp became visible in the feed at p99 under 1.0 s, at most __MAX_VISIBLE__ s. P0.4 saw up to 0.55 s on tmpfs; ADR 0004's overlap is 5 s.
- **`muster_notifier_lag_seconds` agrees.** Its count equals the notices the run made from the feed, plus the holder notices of leases an earlier run left, and its buckets fall between the notices' `created_at` and their sight by long poll ([below](#the-metric-against-the-measurement)).
- **A restart with the clock behind refuses writes until the clock passes the newest stamp, and loses nothing.** With the clock stepped back 240 s and SurrealDB killed and restarted, alone or with `musterd`, with claims live, writes were refused with exit 5 for 239.4 s, no commit got a stamp at or below the newest one before the step, and every notice was delivered once ([below](#a-restart-on-a-clock-that-is-behind)).
- **Memory stays far under the limits.** SurrealDB peaked at __SURREAL_PEAK__ MiB of its 1,152 and `musterd` at __MUSTERD_PEAK__ MiB of its 752 under the notifier's load, with no swap.
- **Three findings, filed:** a hanging webhook delays every other recipient's pushes by up to the 10-second push timeout ([#219](https://github.com/aacruzgon/muster/issues/219), `muster-64`); `musterd` waits out systemd's 90-second stop timeout while a `GET /v1/stream` client is connected ([#216](https://github.com/aacruzgon/muster/issues/216), `muster-61`); and after a step back and a crash, the start's retry of owed pushes skips notices made on the clock that was ahead ([#220](https://github.com/aacruzgon/muster/issues/220), `muster-65`). [Operations](../operations.md#quiet-failures) said the lag was normally the batch window plus a poll; it is a poll, corrected here.

## Conditions

- **The PC:** AMD Ryzen 7 5800X (16 threads), 62 GiB, Debian 13 (kernel 6.12.118), ext4 on its internal NVMe (WD SN770, `WDS100T2B0C`), the disk the deployment's SurrealDB uses. SurrealDB `4.0.1 for linux on x86_64`; Python 3.13.5.
- **The servers,** made by `notifier.py up` under `~/m-p04-load` on that disk: SurrealDB started as `muster-surreal.service` starts it (its wrapper and credential, the capability flags, `surrealkv://...?sync=every&block_cache_capacity=134217728&max_memtable_size=67108864`), and `musterd` in `peer_check = "local"` on `127.0.0.1`, each in a transient user unit with the deployment's `MemoryMax=`: 1152M and 752M. Ports 25431 to 25453; nothing touched 7070, 8000 or the deployment's units, data or runtime directory. The migrate ran in a unit that saw an empty `/run/user/1000`, since a direct admin command refuses while the deployment's `musterd` holds its socket there.
- **The data:** realistic scale, four projects of 500 tasks made by `latency.py seed` (Gate 1's trial projects, 4,180 writes); N4's scale, 50 projects of 10,000 tasks by the same seed, __N4_SEED__.
- **The load** ([Testing](../testing.md#the-notifier-under-load)): N4's 20 agents, 12 writers and 8 watchers. Each writer cycles tasks of its own in one project (create, claim, a note on a task another writer holds, block, unblock, claim, close), at the run's rate in all with exponential gaps, and holds two claims all run, renewed every 4 minutes, on which the others' notes make holder notices. The watchers subscribe to every project's `ready`, `blocked`, `closed`, `expired` and `claimed`; four are pushed to a `muster` webhook stub on loopback that answers at once, and in the hanging runs one more to a stub that holds each request 30 s. 1 write a second is a realistic pace for this deployment, 5 is N4's peak, 20 four times it.
- **No CI.** Each lag run started after a minute with no CI job (`Runner.Worker`) or cargo build on the PC, and the tool probed every 10 seconds; the runs below saw none (load average 0.0 to __MAX_LOAD__). The clock runs overlapped CI jobs (load up to 20); they measure correctness, not time.

## Stamp to visible

Seconds from a commit's versionstamp (`unix_ms << 16`, taken when the commit starts) to each sight, p50 / p95 / p99 / max. "Feed" is the change set's first sight on `GET /v1/stream`, which polls the feed every second as the notifier does; "inbox row" is the notice's `created_at`; "inbox" is the notice's arrival at a long poll (`GET /v1/inbox?wait=10s`); "write to inbox" starts instead at the write's HTTP answer; "push" is the batch's arrival at the healthy stub.

__LAG_TABLE__

- **The inbox is a poll away.** The notifier reads the feed every second and writes a change set's notices at once, so a stamp's notice is in the inbox within one poll plus the write, under 1.1 s at p99 at every load. The batch window, 5 seconds, applies to pushes only.
- **Scale doesn't change it.** __SCALE_SENTENCE__
- **The feed never showed a late stamp.** No change set became visible below a stamp already seen, in __LAG_RUN_COUNT__ lag runs. P0.4 saw one in 6 of 11 runs at 8 to 32 writers hammering the server without pause; here the writes were paced, at most 20 a second, through `musterd`. The overlap was never needed, and the most any stamp took to become visible was __MAX_VISIBLE__ s against its 5 s.
- **`ready` follows the task, not the commit.** `ready` is worked out from the task as the notifier reads it ([`ready_task`](../../crates/musterd/src/notifier.rs)), so a task that its writer claimed before the next poll got none: __READY_SKIPPED__ of the creates and unblocks, every one followed by its claim or block within the audit's 3-second grace. Every other one reached all 8 watchers. That is the design (`muster ready` is the source of truth), and the audit checks it rather than calling it a loss.

### The metric against the measurement

`muster_notifier_lag_seconds` was read from `/metrics` before and after each run.

__METRIC_TABLE__

Its count is every notice the notifier wrote from the feed in the run: the run's own, plus, in __EXTRA_RUNS__, the `expired` notices an earlier run's leftover claims gave their holders, whose inboxes the run doesn't read. It is taken when the notices' transaction has committed, so it sits between their `created_at`, all within 1 s, and their sight by long poll; its p50 and p95 fall in the same buckets as the long poll's, p99 in the 2.5 s bucket for both. Its buckets are too coarse to say more: the first edge is 1 s, and `notifier_lag`'s p95 edge is 15 s.

## A hanging webhook

One watcher's push target held each request 30 s, past `musterd`'s 10-second push timeout. The inbox didn't notice: notices reached inboxes as fast as without it. Pushes to the healthy stub did:

__HANG_TABLE__

The notifier starts a batch's pushes only when the last batch's have all ended (`flush_if_due` waits for `pushing.is_empty()`), so a target that accepts the connection and never answers holds every recipient's next push until its timeout, every batch: the healthy stub got about 30% fewer batches, each later. Nothing was lost, and nothing was pushed twice. Filed as [#219](https://github.com/aacruzgon/muster/issues/219) (`muster-64`), with a fix that keeps the cursor rule. A target that refuses at once (connection refused, the Mac asleep) costs nothing.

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
- **The guard holds both ways.** With `musterd` left running, SurrealDB's restart was a reconnect the SDK made by itself, which no startup check sees; the notifier's check on every poll had already seen the clock behind its newest stamp ([ADR 0004](../decisions/0004-notifications-from-the-change-feed.md)) and kept refusing. With both restarted, the new `musterd`'s first reading refused. Writes were accepted 0.6 to 0.7 s after the clock passed the stamp, within a guard reading (every second).
- **Claims live through it.** Each writer's two held claims, 15-minute leases, were renewed after the guard released writes, and their holders got the notes the others added afterwards.
- **What it can't show:** a forward step larger than the overlap, which the guard can't see by design ([ADR 0004](../decisions/0004-notifications-from-the-change-feed.md)); the step here was taken by a file both processes reread every second, so they stepped within a second of each other.

### Owed pushes after a step back

The runs that killed `musterd` left notices owed to the healthy webhook that were never pushed: 32 of 776 and 12 of 772 in the two 240-s runs, and none in the run that restarted SurrealDB alone. A third run, 90 s ahead, named them: 20 of 504, five per watcher pushed to the stub, all made by the old `musterd` in its last batch window before the kill, with `created_at` from 20:42:52.8 to 20:42:56.8 on the clock that was ahead, while the new `musterd` started at 20:41:32 real time. A starting notifier pushes again only the owed notices made before it started (`retry_owed` keeps `created_at < started`), so these looked newer than the start and were skipped. They stay in the inbox and owed, and a later start, once its clock has passed them, pushes them within the 5 tries and the day. It takes a step back and a crash within a batch window. Filed as [#220](https://github.com/aacruzgon/muster/issues/220) (`muster-65`), with a fix that doesn't follow the wall clock.

### The first attempt, and why `musterd` was killed

The first clock run (offset 90 s) restarted `musterd` with `systemctl --user stop`. With the tool's `GET /v1/stream` reader connected, `musterd` didn't exit on SIGTERM: axum's graceful shutdown waits for every request to end, and an SSE stream never does, so systemd waited its full 90-second stop timeout and sent SIGKILL. By then the clock had passed the stamp, and the new `musterd` found nothing to refuse. Measured alone: a stop took 0.01 s with no client and 90.1 s with one `curl -N .../v1/stream`. Every deploy and restart pays this while any agent runs `muster watch`. Filed as [#216](https://github.com/aacruzgon/muster/issues/216) (`muster-61`); the clock runs above kill `musterd` instead, as a crash would.

## Memory

Peaks over each run, MiB, from each unit's cgroup sampled every second (`current`, `anon`, `memory.peak`), under the deployment's limits: SurrealDB `MemoryMax=1152M`, `musterd` `MemoryMax=752M`.

__MEM_TABLE__

The notifier's load is light next to N4's mixed reads and searches, which take SurrealDB past its limit onto swap ([Operations](../operations.md#surrealdb-at-n4s-scale)); this run doesn't repeat that one.

## Against the targets

| Target | Result |
| --- | --- |
| Stamp to inbox, realistic and N4, p50/p95/p99 | __TARGET_LAG__ |
| `muster_notifier_lag_seconds` agrees | yes: equal counts, same buckets as the long poll |
| Clock behind at restart: writes refused until the clock passes the newest stamp | yes, both ways, 239.4 s for a 240 s step |
| Exactly once into the inbox, no loss, no duplicates, claims live | yes, in every run |
| A slow or hanging webhook doesn't stall the others | **no** for pushes, up to 10 s each batch ([#219](https://github.com/aacruzgon/muster/issues/219)); yes for inboxes |
| Memory under the live limits | yes, far under |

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
