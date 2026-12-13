# N4: memory with `list` paged and searches across every project capped (#151)

Measured on 2026-12-13 on the PC, on scratch servers, for [issue #151](https://github.com/aacruzgon/muster/issues/151): the split of N9's 1,904 MiB between SurrealDB and `musterd` was to move from `1152M` / `752M` to about `1536M` / `368M` once `list` was paged (#233) and searches across every project were capped in `musterd` (PR #364). This note records the numbers; the [first N4 note](n4-memory-and-links.md) has the method and the runs before.

**Verdicts.**

- **`musterd` stays under `368M` at N4.** Under the mix it peaked at 299 to 324 MiB under the limit and at 315 to 338 MiB with none, and it never reached its limit (`memory.events` `max` 0 in every run). Before, it peaked at 602 to 656 MiB in the same mix and at 747 MiB under 8 whole-project `list`s.
- **A search across every project costs `musterd` about 270 MiB at N4, one at a time.** 8 clients of them took it to 272 MiB with two allowed at once and 278 MiB with one, against 580 MiB with none capped. So the cap is one ([below](#the-cap)).
- **A page of `list` costs little.** 8 clients reading 500-task pages (the most there is, as the UI reads them) took `musterd` to 116 MiB.
- **SurrealDB still swaps a little under `1536M`:** 50 to 147 MiB under the mix, 135 to 211 MiB under 8 all-project searches, against 315 MiB under `1152M`. Its `anon` reached 1,271 to 1,332 MiB, as before; with no limit its working set reached 1,674 to 1,767 MiB.
- **The split moves to `1536M` / `368M`**, as #106 decided. The two peaks together, with no limits, are still above 1,904 MiB (1,767 + 338), so SurrealDB stays partly on swap at N4 until S7.
- **Every run overlapped CI** (the PC at load 7 to 58, `ci_job_seen` in every record), so the latencies below are a loaded PC's, and the misses of the 2-second deadline by searches in one project (2.5 to 9%) came with no limit too. A clean run of the mix under `1536M` / `368M` is still owed before N3 is relied on under this split.

## Conditions

- **Servers.** SurrealDB 4.0.1 on `127.0.0.1:18181` with the unit's flags and data path (`sync=every`, the 128 MiB block cache, the 64 MiB memtable), and `musterd` built in release from PR #364 on `100.99.23.103:7181`, each in a transient user unit of its own with the `MemoryMax=` given, both restarted before every run. Nothing touched 7070 or 8000.
- **Data.** A copy of the first N4 note's data (500,000 tasks in 50 projects, 6.8 GB on disk), migrated to schema 8. Its open tasks were all blocked by then (earlier runs had claimed the ready ones), so 400 ready tasks were added to each project first (20,000, 4% more), so claims and closes ran.
- **The tool.** `latency.py mixed` from PR #364, whose `list-all` now reads a page of 500, the largest there is; before #233 it read all 10,000 of a project's tasks. The mix and the bad cases are the first note's: 8 clients without think time, `ready` 30, `show` 25, `list` of live tasks 10, `list-all` 1, claim then close 15, note 8, search in one project 6, search across every project 1, for 10 minutes; 8 clients of one operation for 5 minutes (searches across every project) or 3 (`list-all`). Memory is the cgroup's, sampled every second; figures are peaks in MiB.

## The runs

The cap was two searches across every project at once in the first set of runs, and one in the second.

| Run | Cap | SurrealDB anon | working set | swap | `musterd` peak |
| --- | --- | --- | --- | --- | --- |
| Mix, `1536M` / `368M` | 2 | 1,271 | 1,523 | 147 | 299 |
| Mix, `1536M` / `368M` | 1 | 1,310 | 1,514 | 50 | **324** |
| Mix, no limits | 2 | 1,332 | 1,674 | 0 | **338** |
| Mix, no limits | 1 | 1,326 | 1,767 | 0 | 315 |
| 8 all-project searches, `1536M` / `368M` | 2 | 986 | 1,295 | 135 | 272 |
| 8 all-project searches, `1536M` / `368M` | 1 | 1,166 | 1,475 | 211 | 278 |
| 8 `list`s of 500, `1536M` / `368M` | 2 | 648 | 849 | 0 | 116 |

No unit was killed or restarted. `musterd` never reached its limit; SurrealDB reached its in every limited run but the `list` one.

**What answered** (p50 / p95 ms, of the requests answered):

| | Mix, `1536M` / `368M`, cap 1 | Mix, no limits, cap 1 | Mix, `1152M` / `752M`, before (clean) |
| --- | --- | --- | --- |
| `ready` | 27.2 / 80.9 | 26.0 / 81.3 | 7.7 / 53.3 |
| `show` | 29.2 / 93.1 | 36.3 / 101.6 | 11.8 / 68.3 |
| claim | 36.5 / 103.7 | 41.4 / 110.8 | not run |
| close | 39.0 / 107.1 | 46.9 / 120.5 | not run |
| note | 28.9 / 87.5 | 36.7 / 103.7 | 12.0 / 66.6 |
| `list`, live tasks | 77.7 / 161.9 | 90.6 / 191.4 | 71.1 / 148.9 |
| `list-all` | 31.0 / 84.5 (a page of 500) | 39.2 / 108.6 | 251.9 / 360.1 (all 10,000) |
| search, one project | 1,068 / 2,026; 51 of 2,043 missed the deadline | 1,174 / 2,043; 164 of 1,858 missed | 683 / 1,328; none missed |
| search, every project | none answered: 235 missed the deadline, 98 busy | none: 222 missed, 88 busy | none of 517 answered |

The PC was at load 12 to 34 and 10 to 58 for the two cap-1 mixes, and the no-limit run did worse, so the slower answers and the missed deadlines are the PC's load, not the split. Claim's p95, 104 to 111 ms here, is past N3's 100 ms on this loaded PC; the clean run owed above settles N3 under this split.

## The cap

A search across every project holds what the store sends of every project's hits until it answers or its 2-second deadline drops it. At N4 none answers in time (S7's), and one alone takes `musterd` to about 270 MiB: 8 clients of them peaked at 272 MiB allowing two at once and at 278 MiB allowing one, so two at once rarely overlapped in their big moment, but nothing kept them from doing so, and two would need about 540 MiB. With the cap at one, `musterd`'s worst case is one such search plus the rest of the load: 324 MiB under the mix, 44 MiB under `368M`.

So `musterd` runs one at a time, and another waits for its turn, then is answered busy (503, exit 5, `Retry-After`). In these runs it waited up to 2 seconds: 88 to 98 of the mix's searches across every project and 900 of the bad case's were answered busy.

After the audit of #364 the wait became 400 ms, so that the wait and the search's 2 seconds leave 100 ms of the CLI's 2.5-second attempt: with a 2-second wait, the audit's second search got its turn after 1.5 s and answered at 3.5 s. The runs weren't repeated, so the counts above are the 2-second wait's. The cost is at smaller scale: a lone search takes 1.2 s at 100,000 tasks (#132), so there a second one sent in the first 0.8 s of the first is answered busy.

## For the units

- `muster-surreal.service`: `MemoryMax=1536M`. By the manual's table it would pick the same 128 MiB memtable and 16 MiB cache floor as at `1152M`, so the explicit sizes on the data path still decide them.
- `musterd.service`: `MemoryMax=368M`, the rest of the 1,904 MiB. Its margin over the highest peak measured under it is 44 MiB, and over the highest with no limit 30 MiB. If that is too thin, `1504M` / `400M` gives `musterd` about 60 MiB over its peak for 32 MiB less to SurrealDB, which swaps anyway (a decision for the user, in PR #364).

The scripts and results (`svc.sh`, `runs.sh`, `add_ready.py`, `n4.jsonl`, `measure.log`, `measure-cap1.log`) are in `/home/acruzgon/.claude/rex-agent/share/m-pr364-audit/n4-151-results` on the PC. The databases were deleted; the data can be made again from `~/scratch/n4measure`, the first note's, with `add_ready.py`.
