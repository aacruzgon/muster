# N4: memory under a mixed load (#106) and Busy link writes (#105)

Measured on 2026-12-10 on the PC, on scratch servers, with `main` at `169d256` (after #132's search fold). Both issues carry the decision; this note records the numbers.

**Verdicts.**

- **#106: SurrealDB doesn't stay under 768 MiB at N4; `musterd` stays under 1136 MiB.** Under the mixed load, with no limit, SurrealDB's `anon` reached 1,331 to 1,343 MiB and its working set 1,776 to 1,842 MiB. `musterd` peaked at 607 to 656 MiB. The two working sets together, about 2.4 GiB, are past N9's 2 GB, so no split of the 1,904 MiB holds both peaks without swap. Under `MemoryMax=768M`, SurrealDB swapped 591 MiB, claim's p95 rose to 239 ms and in-project searches started missing the 2 s deadline (118 of 2,063). Every search across every project missed it, at any limit. SurrealDB's memory is search's; `musterd`'s is `list` of a whole project, which has no page, and searches across every project (8 at once took it to 580 MiB, though none answered). **Recommended:** re-split the same 1,904 MiB as `1152M` and `752M` now (measured: 315 MiB swapped, no search missed), give `list` a page, then move toward `1536M` and `368M` ([below](#recommendation-for-106)).
- **#105: Busy link writes stay near 0 at 1×, 2× and 4× of a realistic load.** 1, 2 and 4 link writes were Busy, of 559, 1,051 and 1,890 (0.18 to 0.21%), in runs that overlapped CI; the clean 4× run had none of 1,164. Unpaced, at about 76 writes/s, 96 of 5,478 were (1.75%). **Recommended: defer** ([below](#recommendation-for-105)).
- **Aside:** a write that follows 50 to 200 ms of idle sometimes takes 0.4 to 0.5 s inside `musterd`, so a claim's p95 at a realistic pace can pass N3 ([below](#an-aside-writes-take-about-05-s-at-a-low-rate)).

## Conditions

- **Servers.** SurrealDB 4.0.1 on `127.0.0.1:18181` with the unit's flags and data path (`sync=every`, the 128 MiB block cache and the 64 MiB memtable), and `musterd` on `100.99.23.103:7181`. Each ran in a transient user unit of its own (`systemd-run --user`), so each had a cgroup, with `MemoryMax=infinity` (the control) or the deployment's `768M` and `1136M`. Both were restarted before every run. Nothing touched 7070 or 8000.
- **Data.** 50 projects of 10,000 tasks (500,000; N4), seeded through the API by `latency.py seed`: #132's 100,000 (`lt01` to `lt10`), then `lt11` to `lt42`. The second seed stopped at `lt43` on a close answered 503 at the store's 2 s deadline, with the PC at load 20 (#101's stalls), so `lt51` to `lt58` were seeded whole in place of the eight it left partial, and those eight stayed. 5.4 GB on disk. The runs used the 50 whole projects. Claims drained the ready sets as runs went on, so later runs got more "nothing ready" answers (exit 2).
- **The tool.** `latency.py mixed` and `links` ([Testing](../testing.md#client-side-latency)), run on the PC itself. Memory is the cgroup's, sampled every second: `anon`, the working set (`memory.current` less `inactive_file`, as `muster doctor` counts it), swap, and the main process's `VmRSS`, with `memory.peak` at the end. Figures are peaks, in MiB.
- **Load.** The first set of runs (13:09 to 13:55, Toronto time) overlapped other workers' CI (load 12 to 58 for the memory runs), and the tool marked them `DIRTY`. The memory runs were repeated from 14:02 to 15:03 with no CI job seen, at load 0.8 to 11.5, most of it the run's own. The tables give the clean runs, with the CI-loaded ones beside them where they differ. The three link runs under `768M` (13:40 to 13:55) weren't repeated; the clean link runs are the 4× run without a limit and the unpaced one.

## #106: memory

**The mix.** 8 clients without think time, each drawing operations by weight on random projects: `ready` 30, `show` 25, `list` of a project's live tasks 10, `list` of all 10,000 of a project's tasks 1, claim of the next ready task then close 15, a note 8, a search of one or two of the seed's common words in one project 6, and the same across every project 1. Ten minutes per run. The bad case: 8 clients of searches across every project only, five minutes.

| Run (clean) | SurrealDB anon | working set | RSS | swap | `musterd` anon | `musterd` peak |
| --- | --- | --- | --- | --- | --- | --- |
| Idle after start | 204–361 | 208–365 | 269–427 | 0 | 7–9 | 9–10 |
| Mix, no limits | **1,331** | **1,776** | 1,398 | 0 | 579 | 607 |
| Mix without the all-project searches, no limits | **1,343** | **1,842** | 1,410 | 0 | 630 | **656** |
| 8 all-project searches, no limits | 1,220 | 1,578 | 1,287 | 0 | 569 | 580 |
| Mix, `768M` / `1136M` | 752 | 768 (the limit) | 821 | **591** | 633 | 647 |
| 8 all-project searches, `768M` / `1136M` | 757 | 768 (the limit) | 821 | **484** | 416 | 421 |
| Mix, `1152M` / `752M` (a re-split of the same 1,904 MiB) | 1,073 | 1,151 (the limit) | 1,141 | **315** | 578 | 602 |

The CI-loaded runs agree: SurrealDB's anon reached 1,286 MiB with no limit, and swapped 547 and 429 MiB under `768M`; `musterd` peaked at 461 to 582 MiB.

**What answered** (clean runs; times in ms, p50 / p95, of the requests answered):

| | Mix, no limits | Mix, `768M` / `1136M` | Mix, `1152M` / `752M` |
| --- | --- | --- | --- |
| `ready` | 18.5 / 64.0 | 16.0 / 74.2 | 7.7 / 53.3 |
| `show` | 11.9 / 63.3 | 13.1 / 72.2 | 11.8 / 68.3 |
| claim | 18.7 / 72.9 | 22.6 / **238.5** | not run: every ready set was drained (exit 2) |
| close | 16.0 / 71.3 | 21.1 / 136.2 | not run |
| note | 11.6 / 59.2 | 15.9 / 183.0 | 12.0 / 66.6 |
| `list`, live tasks | 74.6 / 139.0 | 83.1 / 216.7 | 71.1 / 148.9 |
| `list`, all 10,000 | 231.6 / 314.9 | 347.1 / 695.7 | 251.9 / 360.1 |
| search, one project | 622 / 1,179; all 3,002 answered | 978 / 1,837; **118 of 2,063 missed the deadline** (exit 6) | 683 / 1,328; all 3,034 answered |
| search, every project | **none of 489 answered** | **none of 376 answered** | **none of 517 answered** |
| Operations answered in 10 minutes | 50,804 | 36,879 | 39,494, with no claims or closes (not comparable) |

- **SurrealDB's demand at N4 is about 1.3 GiB of anon and 1.8 GiB of working set,** and search in one project is what drives it: alone it took SurrealDB to 1,235 MiB, and without the all-project searches the mix peaked the same. A full-project `list` comes next (931 MiB alone). O1's mix without search reached 480 MiB of anon ([Operations](../operations.md#surrealdb-at-n4s-scale)). The cache and memtable settings bound only their own 192 MiB.
- **Under `768M`, SurrealDB lives on swap,** about 0.5 to 0.6 GiB of it, as O1 found. The cost is now measured: claim's p95 rose from 73 to 239 ms, past N3's 100 ms; in-project searches missed the deadline 6% of the time; and the run got through 27% fewer operations.
- **`musterd` peaked at 607 to 656 MiB,** under its `1136M` with about 480 MiB to spare. **Its memory is `list` of a whole project and search across every project, not search in one** (the runs of one operation, below). `list` has no page, so each call holds a project's 10,000 tasks; the mix made one in a hundred. A search across every project holds what #132's fold has received until the 2 s deadline drops it with its request: none answered, but 8 at once took `musterd` to 580 MiB (569 of anon) with no limit and 421 MiB under `768M`, where SurrealDB, swapping, sent less before the deadline. In the mix, at one in 96 operations, they didn't raise the peak.
- **Every search across every project missed the deadline,** 3,782 in the clean runs and 2,972 in the CI-loaded ones, with or without a limit. At 500,000 tasks SurrealDB's scoring of one common word (the seed draws every task's text from 33 words) takes longer than the store allows; every run had 8 clients going, so a lone search on an idle server wasn't timed. That is S7's (#132's "still open").

**One operation at a time** (8 clients, 3 minutes, no limits, load 4 to 9):

| | SurrealDB anon | working set | `musterd` anon | `musterd` peak | p50 / p95 ms |
| --- | --- | --- | --- | --- | --- |
| `list` of all 10,000 of a project's tasks | 931 | 1,194 | 713 | **747** | 349 / 488 |
| search, one project | **1,235** | 1,463 | 36 | 39 | 633 / 1,186 |

### Recommendation for #106

The demand at N4 is SurrealDB about 1.35 GiB of anon (1.8 GiB of working set), driven by search, and `musterd` 0.6 to 0.75 GiB, driven by `list` of a whole project. Together they are past 1,904 MiB, so N9's 2 GB holds today only with SurrealDB partly on swap. Within that:

1. **Now: re-split the same 1,904 MiB as SurrealDB `1152M` and `musterd` `752M`.** Measured: SurrealDB swapped 315 MiB instead of 591, no in-project search missed the deadline (0 of 3,034, against 118 of 2,063 under `768M`), and a note's p95 was 67 ms against 183. `musterd` peaked at 602 MiB in the mix and at 747 MiB with 8 full-project `list`s at once (713 MiB of it anon), 5 MiB under 752M by `memory.peak`: more full lists at once than that, and the kernel reclaims its page cache and then, since the unit sets no `MemorySwapMax=`, swaps it on the PC (on a host without swap it kills it and systemd restarts it). Claims and closes weren't exercised under this split (the ready sets were drained), so claim's p95 against N3 is unmeasured there; notes, which go through the store's same retry and commit path, were, and so was `ready`, the read a claim makes first.
2. **Next: give `list` a page, as `ready` has.** It is `musterd`'s largest consumer; in-project search took 39 MiB. The other is search across every project (580 MiB with 8 at once, above), so 368M also wants those capped in number (#106's earlier suggestion) or S7 to make them cheap. Then `musterd` needs a few hundred MiB at most, and the split can move to about SurrealDB `1536M` and `musterd` `368M`, which holds SurrealDB's 1.35 GiB of anon without swap. This wants a run of the mix and of 8 all-project searches with the page before it is set.
3. **S7 is what brings SurrealDB down,** and what makes a search across every project answer at all at N4.

Keeping `768M` and `1136M` (O1's option (a)) costs claim's p95 (239 ms, past N3) and 6% of in-project searches on this load. Raising N9 is the other way out: the measured demand without swap is about 2.7 GB (2,589 MiB: SurrealDB's 1,842 MiB working set and `musterd`'s 747 MiB).

## #105: link writes answered Busy

**The load.** 8 agents, each in a project of its own (`lt51` to `lt58`), loop: claim the next ready task, link it to another ready task of the project (`relates_to`, then `blocks`), a note after each, unlink both in reverse with a note after each, and close. That is 10 writes per task, 4 of them link writes, so 40% of writes bump `counter:graph`. Each write waits an exponential time first, so the agents' writes arrive independently at about the target rate in all; the achieved rate is lower, since each agent's own write time adds to its waits. Five minutes per rate (three for the controls). No write was retried by the tool: a Busy answer (exit 5) is what was left after the store's three retries. N4's peak is 5 writes/s; Phase 3's realistic load is about that, with links a minority of it, so these runs overstate the link share.

| Target / achieved writes/s | SurrealDB | Link writes | **Busy** | Other writes Busy | PC load |
| --- | --- | --- | --- | --- | --- |
| 5 / 4.4 (1×) | `768M` | 559 | **1 (0.18%)** | 0 of 839 | 7.9–25.4 (CI) |
| 10 / 8.6 (2×) | `768M` | 1,051 | **2 (0.19%)** | 0 of 1,577 | 2.5–16.5 (CI ending) |
| 20 / 15.5 (4×) | `768M` | 1,890 | **4 (0.21%)** | 0 of 2,836 | 3.2–11.4 (CI) |
| 20 / 15.9 (4×) | no limit | 1,164 | **0** | 0 of 1,746 | 1.0–2.4 |
| unpaced / 76 | no limit | 5,478 | **96 (1.75%)** | 0 of 8,242 | 1.1–1.8 |

The three runs under `768M` overlapped CI jobs (the tool marked them `DIRTY`) and weren't redone; CI load can only add overlaps, so their Busy rates are an upper bound. The unpaced run drained its eight projects' ready sets: the tool counted 149 requests/s, but 13,115 of them were claims that found nothing ready (exit 2) and wrote nothing, so its writes were about 76/s, 30 of them link writes.

- **At 1× to 4×, Busy link writes are about 1 in 500.** Two link writes conflict only when their transactions overlap; at these rates a link transaction (p50 10 to 65 ms) rarely overlaps another, and the store's retries absorb most of the overlaps that happen. The 37 to 58% of #105's evidence came from 16 writers seeding links back to back.
- **Unpaced, 1.75% are Busy,** with 8 agents writing as fast as the server answers, about 15 times N4's peak.
- No note, claim or close was Busy in any run.

### Recommendation for #105

**Defer.** At realistic and 4× load the rate is 0.2%, and a Busy link writes nothing and is safe to retry (exit 5). The bulk writer, the seed and any import, already retries ([Testing](../testing.md#client-side-latency)).

If it is wanted later, the cheapest fixes, in order of cost:

1. **Bump `counter:graph` only for `blocks` and `parent_of`** (#105's option 2). `relates_to` and `duplicates` have no cycle rule ([Concurrency](../concurrency.md#write-skew-and-how-each-rule-avoids-it)). Two lines in `crates/muster-store/src/write.rs`. Risk: low; the rules those two kinds have (no edge twice, a duplicate keeps its edge) rest on the ends' `rev`, which every link and unlink still bumps. On this load, half of whose links are `relates_to`, it would leave only the `blocks` pairs, about a quarter, to conflict; it does nothing for a plan wired with `blocks` and `parent_of`.
2. **Enrol the cycle walk's tasks instead of a global record.** The walk from `to` reads each task it reaches; reading them `FOR UPDATE` (4.0.1 enrols a record read so in the commit's conflict check, [review Q1](../reviews/surrealdb-docs.md#q1-select--for-update-instead-of-the-dependants-rev-bumps)) makes two links that could close a cycle together conflict: for `a->b` and `c->d` to close one, `b` must reach `c` and `d` must reach `a` through old edges, so each walk reaches the other's source, which the other writes (its `rev`). Links in unrelated parts of the graph then never conflict. Risk: medium. It needs P0.5's racing proof, both commit orders and three or more writers, beside a control without it; a long walk enrols many tasks, so a link now conflicts with claims and closes of the tasks downstream of it; and unlinks, which can't close a cycle, would bump nothing global.

Per-project counters aren't sound: a cycle can cross projects.

### The walk's locks instead of the counter (#105)

Done on 2026-12-24, the second fix above: the cycle walk reads each task it reaches `FOR UPDATE`, and no link or unlink writes `counter:graph` any more ([why it is enough](../concurrency.md#why-the-walks-locks-are-enough)). 4.0.1's `FOR UPDATE` takes a record or a parameter that holds one, not an array, so a hop locks its tasks in a `FOR` loop, in the request that finds the next hop.

Measured on the PC, on a scratch N4 database under the deployment's limits, at load 30 to 37 from CI and other agents. Each writer has a project of its own and links random pairs of its closed tasks, two `blocks` to one `relates_to`, unlinking 30% again, with no client retry; 7 s a row, the two builds by turns:

| Writers | Counter: writes, Busy | Links a second | Locks: writes, Busy | Links a second |
| --- | --- | --- | --- | --- |
| 2 | 81, **8.6%**; 83, **9.6%** | 9; 8 | 185, **0**; 149, **0** | 21; 16 |
| 5 | 130, **37%**; 113, **35%** | 10; 9 | 343, **0**; 321, **0** | 38; 34 |
| 16 | 175, **69%**; 160, **70%** | 7; 6 | 637, **0**; 515, **0** | 70; 56 |

With 16 writers a link's p95 fell from 770 and 887 ms to 234 and 289 ms. These writers are unpaced, so the Busy rates before are far above a realistic load's 0.2% (above).

## An aside: writes take about 0.5 s at a low rate

Not memory and not Busy, but found on the way, and it bears on N3. In the link runs at 5 to 20 writes/s, every kind of write had a p50 of 7 to 65 ms and a p95 of 430 to 780 ms, with SurrealDB limited or not, at load 1 to 2 as at 25. Unpaced, the p95 was 11 to 92 ms. `musterd`'s own `latency_us` shows the same, so it is inside the server: 708 of 3,782 POSTs took over 300 ms in the 4× run. `musterd`'s log shows no reconnect or sign-in.

A probe made it plain: one client writing notes one after another, with a fixed idle gap between them (server times, ms):

| Gap between writes | n | p50 | p90 | p95 | max | over 300 ms |
| --- | --- | --- | --- | --- | --- | --- |
| none | 150 | 4.6 | 4.8 | 4.9 | 11.8 | 0 |
| 50 ms | 150 | 5.7 | 8.4 | 492.3 | 539.7 | 9 |
| 200 ms | 150 | 6.8 | 385.7 | 390.7 | 597.6 | 48 |
| 1 s | 60 | 6.7 | 11.6 | 175.6 | 214.5 | 0 |

A write after the server was idle for 50 to 200 ms sometimes waits about 0.4 to 0.5 s; back to back, none does. Agents write at that pace, so a claim's p95 at a realistic rate can be past N3's 100 ms, which Gate 1, timing calls back to back, couldn't see. The cause isn't known; it wants an issue of its own.

## Where things are

The scratch directory on the PC is `~/scratch/n4measure`: the data (`run/data`, 5.4 GB, schema 3), the scripts (`svc.sh` starts and stops the units, `runs.sh` and `extra*.sh` ran the sets), the samples (`run/n4.jsonl`) and the logs. `run/home/.local/share/muster/exports/` holds `migrate`'s pre-migration export (0.5 GB). Every process was started under a recorded unit or pid (`run/pids`) and stopped.
