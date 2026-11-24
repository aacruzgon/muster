# Testing strategy

The tests that matter most prove claims stay atomic under real concurrency against a real SurrealDB server (N1). Everything else supports them. Each layer runs against real SurrealDB, never a mock of it, because the engine's conflict behaviour is the thing being relied on.

| Layer | What it proves | Runs against | When |
| --- | --- | --- | --- |
| Domain unit and property tests | State transitions, readiness and brief rendering obey the lifecycle rules for any sequence of operations | pure Rust, no database | every commit |
| Store tests | Every query and write does what it says; migrations apply from empty and from each earlier schema | embedded SurrealDB (`mem://` and a temporary `surrealkv://`) | every commit |
| API contract tests | Every command's `--json` output and exit code match their snapshots | `musterd` over embedded SurrealDB | every commit |
| Concurrency tests | Exactly one winner per claim; no lost updates; no cycles from racing links; capacity limits hold | `surreal start` server, many processes | every commit (short), nightly (long) |
| Fault injection | Kill or stall `musterd` or SurrealDB mid-write; nothing half-applied, and idempotency keys stop double writes | server, with a proxy that delays and drops | nightly |
| `rex-agent` integration | Spawn, renew, close, release and death of a worker change the task as the integration table says | a fake worker that fires real hooks | every commit |
| Upgrade matrix | The whole suite on the pinned SurrealDB and on the newest release | both server versions | nightly |
| Load test | N2, N3, N4 and N9 targets met at full scale | the PC, from the Mac | before each release |

## The concurrency tests in detail

- **Claim race.** 100 tasks, 20 processes, each claiming as fast as it can for 60 seconds (10 minutes nightly). Afterwards, each task's events show exactly one claim per lease period, and no two live claims ever overlapped.
- **History check.** Each process logs its requests and answers with timestamps. A checker confirms the history is linearizable: some order of the operations, consistent with real time, explains every answer.
- **Racing links.** The case from Concurrency: `a->b` and `c->d` added at once while `b->c` and `d->a` exist. Exactly one of the two links succeeds, every time, across 10,000 runs.
- **Lease expiry under load.** Leases of 1 second, renewals randomly withheld. Each task is either held by a renewing holder or back in ready within the reaper interval, never both.
- **Sleep and wake.** A holder stops renewing past its lease, then renews: it succeeds if no one claimed the task in between, and gets exit 4 otherwise.
- **Claim against a new blocker.** One process claims `b` while another runs `link a blocks b`, `reopen a` or `block a`. `b` never ends up in progress with an open blocker.
- **Renewal after an intervening claim.** A holds `t`; its lease expires; B claims and releases `t`; then A renews. A must get "lease lost", because the epoch moved.
- **Lost answer.** The connection is cut after a claim commits. The CLI's retry with the same key returns the original token, and a fresh claim by the same agent returns it too.

## Fault injection

A small TCP proxy sits between `musterd` and SurrealDB and can delay, drop or cut connections on command. Tests then:

- kill SurrealDB with `SIGKILL` during commits and check every acknowledged write survives (N5);
- cut the connection after a write was sent but before its answer, and check that the client's retry, carrying the same idempotency key, returns the first answer and writes nothing twice;
- restart `musterd` with claims live, and check leases, the reaper and the notifier resume correctly.

**Where tests run.** CI runs the per-commit layers on Linux and macOS. The nightly layers run on the PC from a systemd timer, against a separate test namespace on a separate SurrealDB port, never the live database.
