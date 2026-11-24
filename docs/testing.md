# Testing strategy

The tests that matter most prove claims stay atomic under real concurrency against a real SurrealDB server (N1). Everything else supports them. Every test of the store, of claims and of faults runs against real SurrealDB, never a mock of it, because the engine's conflict behaviour is the thing being relied on. The domain tests need no database, and T0's `MemStore` is a stand-in that lets the server and CLI lanes start before the real store lands ([Roadmap](roadmap.md)); no claim of atomicity is tested on it.

| Layer | What it proves | Runs against | When |
| --- | --- | --- | --- |
| Domain unit and property tests | State transitions, readiness and brief rendering obey the lifecycle rules for any sequence of operations | pure Rust, no database | every commit |
| Store tests | Every query and write does what it says; migrations apply from empty and from each earlier schema | embedded SurrealDB (`mem://` and a temporary `surrealkv://`) | every commit |
| API contract tests | Every command's `--json` output and exit code match their snapshots | `musterd` over embedded SurrealDB | every commit |
| Concurrency tests | Exactly one winner per claim; no lost updates; no cycles from racing links; capacity limits hold | `surreal start` server, many processes | every commit (short), nightly (long) |
| Fault injection | Kill or stall `musterd` or SurrealDB mid-write; nothing half-applied, and idempotency keys stop double writes | server, with a proxy that delays and drops | nightly |
| `rex-agent` integration | Spawn, renew, close, release and death of a worker change the task as the integration table says | a fake worker that fires real hooks | nightly on the PC, and before each change to `rex-agent`'s Muster code (it lives outside this repository) |
| Upgrade matrix | The whole suite on the pinned SurrealDB and on the newest release | both server versions | nightly |
| Load test | N2, N3, N4 and N9 targets met at full scale | the PC, from the Mac | before each release |

## The concurrency tests in detail

- **Claim race.** 100 tasks, 20 processes, each claiming as fast as it can for 60 seconds (10 minutes nightly). Afterwards, each task's events show exactly one claim per lease period, and no two live claims ever overlapped. Beside it, ported from [spike P0.5](spikes/p0-5.md), a 20-way race on one task runs twice: with the racers released before `begin`, and with a barrier after every racer's read, so all 20 snapshots read `open` before anyone writes, the harder case.
- **History check.** Each process logs its requests and answers with timestamps. A checker confirms the history is linearizable: some order of the operations, consistent with real time, explains every answer.
- **Racing links.** The case from Concurrency: `a->b` and `c->d` added at once while `b->c` and `d->a` exist. Exactly one of the two links succeeds, every time, across 10,000 runs. A control run without the `counter:graph` bump must close the cycle, as it did in 500 of 500 of P0.5's runs, so a test that can't see the skew fails loudly. The claim-against-a-new-blocker tests below keep a no-bump control the same way.
- **Lease expiry under load.** Leases of 1 second, renewals randomly withheld. Each task is either held by a renewing holder or back in ready within the reaper interval, never both.
- **Sleep and wake.** A holder stops renewing past its lease, then renews: it succeeds if no one claimed the task in between, and gets exit 4 otherwise.
- **Claim against a new blocker.** One process claims `b` while another runs `link a blocks b`, `reopen a` or `block a`. In commit order, either the claim came first (and `b` keeps it, with the orchestrator told), or the claim was refused. A claim never commits after the change that made `b` unready.
- **Renewal after an intervening claim.** A holds `t`; its lease expires; B claims and releases `t`; then A renews. A must get "lease lost", because `last_claim` is now B's and the epoch moved.
- **A released token is dead.** A holds `t` and releases it (or `rex-agent` does, or `--force` blocks it); then A renews. A gets "lease lost", though nobody claimed `t` since.
- **A take-back stops a reaped holder.** A's lease on `t` expires and the reaper ends it. The orchestrator runs `block --force` then `unblock` (or `close --outcome wontfix` then `reopen`); then A renews. A gets "lease lost", because the block or close marked its `last_claim` released.
- **A release races a renewal.** A's lease on `t` expires and the reaper ends it. `rex-agent` releases A's claim while A's renewal is in flight. Either the renewal commits first and the release ends the revived claim, or the release commits first and the renewal gets "lease lost"; afterwards `t` is open with A's `last_claim` released, every time.
- **A holder repeats its claim.** A's lease on `t` expires and isn't reaped; A claims `t` again and gets its own token back, renewed, while B's claim of `t` at the same moment is refused.
- **Lost answer.** The connection is cut after a claim commits. The CLI's retry with the same key returns the original token, and a fresh claim by the same agent returns it too.

- **The change feed under load** (ported from [spike P0.4](spikes/p0-4.md) to S6 and R4). Writers log every attempt; a follower runs the notifier's loop with its overlap; a watchdog records stamps that became visible below one already seen; afterwards an audit re-reads the feed from the start. Every committed change is delivered, none is lost, and repeats are only those the overlap re-read. R4's version also restarts SurrealDB with the clock behind the newest stamp, and checks that `musterd` refuses writes until the clock passes it, and it measures the time from a stamp to its visibility on the PC's own disk.

## The store tests in detail

Ported from [spike P0.1](spikes/p0-1.md) and its audit, to S2 and S3, against `surrealkv://`:

- **Id order is asked for.** Listing a project returns 1..=n in order, every time. The project holds tasks created in a shuffled order, with numbers across digit boundaries (9, 10, 100), and the list is read several times, because the unordered scan changed its order between runs (0 to 2,220 of 10,000 positions out of place) and one run can pass by luck. A second check reads the store's query text: every query that returns tasks, links or notes in id order says `ORDER BY id`, so dropping it fails even on a run where the scan happened to come back sorted. The nightly run does the first check at P0.1's scale, 10,000 tasks in a project among 50,000.
- **Ids are integers only.** After the creates, a project's whole key range, `task:[project, NONE]..=[project, ..]`, holds only records whose number is an `int`: a query for any other type returns none. A control inserts `['uwb', '17']` and `['uwb', 17.0]` with a raw query, and the check must find them, so a check that can't see a stray id fails loudly. The number comes from `project.next_number`, an `int` (never a `u32`, which would make the id `['uwb', 1u32]`).
- **Ids are never reused.** `Store` has no method that deletes a task, and no query in the store's text says `DELETE` on `task` or `UPSERT`s one; a second `CREATE` of an id fails.
- **The counter is one query.** A create that fails after the increment leaves `next_number` as it was (P0.1 saw 1 → 2 when the two were separate statements), and the number issued is the counter's value before the increment.

## Fault injection

A small TCP proxy sits between `musterd` and SurrealDB and can delay, drop or cut connections on command. Tests then:

- kill SurrealDB with `SIGKILL` during commits and check every acknowledged write survives (N5);
- cut the connection after a write was sent but before its answer, and check that the client's retry, carrying the same idempotency key, returns the first answer and writes nothing twice;
- restart `musterd` with claims live, and check leases, the reaper and the notifier resume correctly.

**The throwaway server and the proxy** are `muster-testkit`'s `surreal` and `proxy` modules ([roadmap T1](roadmap.md#phase-1-server-and-cli-core)):

- `ScratchServer` starts `surreal start` on a free loopback port, with the capability flags of [Security](security.md#surrealdb-credentials), a random root password and its data in a temporary directory (`surrealkv:`) or `memory`. By default it defines the same namespace, database and users as production (`muster`/`main`, with `musterd` as editor, `muster_admin` as owner and `muster_backup` as viewer), so token sessions work against it as they do for real. It can be killed with `SIGKILL` and restarted on the same data and port (X1's "acknowledged writes survive"), and dropping it kills its own process and removes its data.
- The binary is `MUSTER_SURREAL_BIN`, then `surreal` on `PATH`, and its version must be the pin (4.0.1, [ADR 0001](decisions/0001-build-own-tracker-on-surrealdb.md)) unless `MUSTER_SURREAL_VERSION` names another, which is how the upgrade matrix runs the suite on the newest release. With no binary, a test that needs one is skipped with a message on stderr; `MUSTER_REQUIRE_SURREAL=1` makes that a failure, and CI sets it. A binary of the wrong version always fails.
- `FaultProxy` sits between a client and that server and, on command, delays traffic, stops forwarding it (`drop_traffic`), cuts every connection, or cuts the next connection that sends data after N bytes of what it sends, so a write is delivered and its answer is lost. A cut leaves the server's side open for 300 ms, so the server can finish a request it was handed in full; SurrealDB 4.0.1 cancels a request still running when its connection closes, so a write that takes longer is lost rather than committed, and a lost-answer test checks that the write committed before it judges the retry. It counts connections, bytes and cuts, so a test can show its fault was applied before it judges the result ([rule 17](development/rust-style.md#tests)).

**Where tests run.** CI runs the per-commit layers on Linux, on the PC's self-hosted runners, with SurrealDB 4.0.1 installed from its release for the tests that need a server; nothing runs on macOS in CI yet, so the CLI's Mac build is checked locally before a push ([Pull requests and CI](development/pull-requests.md#ci)). The nightly layers run on the PC from a systemd timer, against a separate test namespace on a separate SurrealDB port, never the live database.

**Contract snapshots.** Besides the `--json` goldens, `muster-api` checks the `/v1/stream` item's schemas against a committed snapshot, because oasdiff doesn't classify changes inside an `itemSchema` (oasdiff #1167; [ADR 0002](decisions/0002-openapi-3-2-contract.md)).
