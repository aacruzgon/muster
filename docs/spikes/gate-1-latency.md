# Gate 1: N2 and N3 latency from the Mac

**Verdict after the third run: N2 and N3 are met from the Mac, so Gate 1 passes.** The third run ([below](#third-run-after-the-equality-pair-rewrite)) measured `fe61ee4`, in which in-project `ready` and `claim --next` seek `task_status` by project and status ([#103](https://github.com/aacruzgon/muster/pull/103)), on freshly seeded data at N4's scale, with AirDrop set to "No One" on the Mac. From the Mac, in two runs, the CLI's p95 is 38.6 and 47.8 ms for `ready` in one project, 32.4 and 27.4 ms for `show`, 30.0 and 31.9 ms for claim, and 35.0 and 35.3 ms for close:

- **In-project `ready` takes 11 to 12 ms in `musterd` at p95,** down from 57 to 61 ms. From the PC, the CLI's p95 is 13.0 ms.
- **Run 2's `ready` is 2.2 ms inside N2.** `musterd`'s time was the same in both runs; the Mac and its link made the difference ([below](#against-the-targets-third-run)).
- **N2's `ready` is judged per project,** by the user's decision of 2026-12-09, since agents always pass `--project`. `ready` across every project took 219 ms through the CLI from the Mac. It isn't part of the gate; it is [#102](https://github.com/aacruzgon/muster/issues/102).

The second and first runs are kept below as they were measured.

## Third run: after the equality-pair rewrite

### Conditions and versions (third run)

| | Mac (client) | PC (server, and second client) |
| --- | --- | --- |
| Machine | Apple M3 Pro, macOS 27.2.1, Wi-Fi (`en0`), AirDrop set to "No One" (`com.apple.sharingd` `DiscoverableMode` is `Off`) | AMD Ryzen 7 5800X, 62 GB, Debian 13, wired |
| Software | `muster` built `--release` from `fe61ee4`, rustc 1.99.1, Python 3.15.2 | `musterd` and `muster` built `--release` from `fe61ee4`; SurrealDB `4.0.1 for linux on x86_64`; Python 3.13.5 |
| Path | Tailscale, direct to `192.168.40.89:41641` (no relay), as in the earlier runs | |

- **The server** was started as before ([the start script](#the-start-script)), under `~/gate1-run3` on ports 18171 and 7171, with `define-users`' statements sent to `/sql` as root. `musterd admin migrate` applied `0001_init` and `0002_task_status_first`, so the database was at schema 2; the rewrite is in the queries, not in a migration. SurrealDB, `musterd`, the seed and the build loop ran under recorded pids, and each was stopped by its pid or had ended. The directory, 5.8 GB, was deleted afterwards.
- **The data** was made the same way. `latency.py seed` from the PC built `tp01` to `tp04` (500 tasks each), then `lt01` to `lt50` (10,000 each): 1,049,750 writes in 26.2 minutes with 16 workers. The data directory was 4.9 GB, and SurrealDB's resident size was 807 MiB.
- **The seed's links fell short.** `seed` checks its creates and closes, but not its links or notes. Of its 27,592 link writes, `musterd` answered 9,883 Busy (503) and refused 407 (422). So the database held 15,388 `parent_of` links where the seed asked for about 25,000, and 1,914 `blocks` links of about 2,500; in `lt20`, 34 of the 550 open tasks were blocked rather than 50. The refusals are expected: each epic's ten children are drawn at random from the project, and a task drawn by two epics can't have two parents. The Busy answers come from `counter:graph`, which every link change bumps so that two link changes always conflict ([Concurrency](../concurrency.md#write-skew-and-how-each-rule-avoids-it)): the seed's 16 workers link in different projects, but all of them write that one record. #104's audit reproduced it on a scratch server on `fe61ee4`, with 16 projects of 1,000 tasks and 16 workers: 326 of 880 link writes were answered Busy, and none of the 1,584 note writes made alongside them. With one worker, none of 220 was. With the bump taken out of a throwaway build, none of 880 was. The earlier runs' logs were deleted, so whether their data had the same shortfall isn't known. It doesn't change what was measured: in-project `ready` seeks the project's 550 live tasks either way, and a page holds 20. The audit timed `ready` over HTTP on the PC on a 10,000-task project with every link, then with its links thinned to this run's share (312 `parent_of` of 489, 34 `blocks` of 50): its p95 went from 10.5 to 10.4 ms, while a second project left whole stayed at 10.6 ms.
- **Projects.** Mac run 1 used `lt01` to `lt06` and run 2 used `lt07` to `lt12`. The PC's run used `lt13` to `lt18`, the information rows `lt19`, and the contention runs `lt21` to `lt27`, each claimer count on a fresh project. `ready` was timed on each run's first project.
- **The Mac's link.** 600 pings 50 ms apart to the PC's LAN address were sent before and after each Mac run. 0 to 3 of them (0 to 0.5%) came back after more than 20 ms, with a p95 of 6.0 to 7.8 ms and a maximum of 31.8 ms. After the information rows, 13 did (2.2%), all in one burst of 0.9 s with a maximum of 38 ms. AWDL's every-524 ms pattern didn't come back.
- **Load.** The PC's load was 0.3 to 1.1 during the measurement runs, and the Mac's was 3.4 to 6.7. No CI job (`Runner.Worker`) or cargo build was seen in any 10-second probe of any run, except the deliberate builds of the [loaded contention runs](#claims-under-contention-third-run). A CI job had run on the PC from before 16:27 to 16:31, before `musterd` was built. The clock guard ([#98](https://github.com/aacruzgon/muster/issues/98)) didn't trip in the 55 minutes `musterd` ran.
- **The tool** gained `measure --ready-limit`, the page `ready` asks for, for the [information rows](#information-rows-not-part-of-the-gate). Everything else ran as in the second run.

### Results (third run)

Each command was run 1,000 times after 50 untimed warm-ups, with the same paths as before: **HTTP** is the request alone, **CLI** is the `muster` process, and **Server** is `musterd`'s `latency_us` for the CLI's requests (from the Mac) or the HTTP ones (from the PC). Times are in ms, as p50 / p95 / p99 / max. Every call succeeded.

**From the Mac.** Run 1 ran from 16:58 to 17:03 and run 2 from 17:04 to 17:09 (America/Toronto, 2026-12-09).

| Command | Path | Run 1 | Run 2 | Target (p95) |
| --- | --- | --- | --- | --- |
| `ready` | HTTP | 22.2 / **28.5** / 34.9 / 73.3 | 25.9 / **34.1** / 48.5 / 99.6 | 50 |
| `ready` | CLI | 32.4 / **38.6** / 51.1 / 118.9 | 37.6 / **47.8** / 60.0 / 145.3 | 50 |
| `ready` | server | 10.5 / 11.2 / 12.1 / 97.2 | 11.0 / 11.9 / 12.8 / 94.8 | |
| `show` | HTTP | 13.8 / **21.2** / 28.1 / 121.9 | 14.2 / **20.9** / 30.5 / 94.9 | 50 |
| `show` | CLI | 20.7 / **32.4** / 66.9 / 107.1 | 20.2 / **27.4** / 34.2 / 105.2 | 50 |
| `show` | server | 4.9 / 5.2 / 6.0 / 89.9 | 4.8 / 5.2 / 5.4 / 84.2 | |
| claim | HTTP | 12.6 / **18.0** / 24.0 / 124.2 | 12.7 / **19.3** / 28.1 / 124.2 | 100 |
| claim | CLI | 23.3 / **30.0** / 37.5 / 111.8 | 23.2 / **31.9** / 42.4 / 118.5 | 100 |
| claim | server | 3.4 / 3.8 / 5.1 / 87.7 | 3.4 / 3.8 / 5.0 / 87.6 | |
| close | HTTP | 15.3 / **22.1** / 497.6 / 674.1 | 15.2 / **24.0** / 57.7 / 583.4 | 100 |
| close | CLI | 25.5 / **35.0** / 47.4 / 145.2 | 25.6 / **35.3** / 47.3 / 68.2 | 100 |
| close | server | 4.0 / 5.1 / 5.9 / 85.1 | 4.0 / 5.2 / 6.4 / 619.4 | |
| CLI start (`muster --version`) | | 2.7 / 2.9 / 3.5 / 15.2 | 2.8 / 3.0 / 3.6 / 8.0 | 20 (N9) |

**From the PC.** The run went from 17:09 to 17:11, on the server host.

| Command | HTTP | CLI | Server | Target (p95) |
| --- | --- | --- | --- | --- |
| `ready` | 11.0 / **11.6** / 11.9 / 15.3 | 12.5 / **13.0** / 13.1 / 14.2 | 10.8 / 11.3 / 11.7 / 15.1 | 50 |
| `show` | 4.9 / **5.2** / 5.3 / 6.0 | 6.2 / **6.5** / 6.7 / 48.5 | 4.7 / 5.0 / 5.2 / 6.5 | 50 |
| claim | 3.3 / **3.5** / 3.6 / 5.0 | 4.7 / **4.9** / 5.0 / 5.4 | 3.1 / 3.3 / 3.5 / 29.6 | 100 |
| close | 5.6 / **6.7** / 7.1 / 10.8 | 5.4 / **6.4** / 6.7 / 7.4 | 5.4 / 6.5 / 6.9 / 10.6 | 100 |
| CLI start | | 0.9 / 1.0 / 1.0 / 1.0 | | 20 (N9) |

### The three runs side by side

p95 in ms: two Mac runs each (the first run's runs 1 and 3, then runs 1 and 2), and the PC's one run each.

| Command | Path | First, Mac | Second, Mac | Third, Mac | First, PC | Second, PC | Third, PC | Target |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `ready` | CLI | 160.3, 160.5 | 105.8, 106.6 | **38.6, 47.8** | 50.0 | 62.7 | **13.0** | 50 |
| `ready` | HTTP | 132.5, 137.0 | 72.9, 83.1 | 28.5, 34.1 | 48.0 | 60.8 | 11.6 | |
| `ready` | server | 53.7, 49.8 | 56.7, 59.6 | 11.2, 11.9 | 47.6 | 60.5 | 11.3 | |
| `show` | CLI | 106.6, 105.2 | 31.6, 32.5 | **32.4, 27.4** | 6.6 | 6.5 | 6.5 | 50 |
| `show` | HTTP | 22.2, 29.7 | 19.7, 22.3 | 21.2, 20.9 | 5.1 | 5.2 | 5.2 | |
| claim | CLI | 111.5, 107.3 | 31.1, 33.4 | **30.0, 31.9** | 5.0 | 4.9 | 4.9 | 100 |
| claim | HTTP | 25.3, 24.6 | 18.3, 18.1 | 18.0, 19.3 | 3.4 | 3.5 | 3.5 | |
| close | CLI | 111.5, 116.0 | 31.7, 35.4 | **35.0, 35.3** | 6.3 | 6.4 | 6.4 | 100 |
| close | HTTP | 37.3, 102.5 | 23.6, 23.1 | 22.1, 24.0 | 6.5 | 6.7 | 6.7 | |
| CLI start | | 2.9, 2.9 | 2.9, 2.9 | 2.9, 3.0 | 1.0 | 1.0 | 1.0 | 20 (N9) |

### Against the targets (third run)

| Target | From the Mac (CLI) | From the PC (CLI) |
| --- | --- | --- |
| N2 `ready` in one project < 50 ms p95 | met (38.6 and 47.8 ms) | met (13.0 ms) |
| N2 `show` < 50 ms p95 | met (32.4 and 27.4 ms) | met (6.5 ms) |
| N3 claim < 100 ms p95 | met (30.0 and 31.9 ms) | met (4.9 ms) |
| N3 close < 100 ms p95 | met (35.0 and 35.3 ms) | met (6.4 ms) |
| N9 CLI start < 20 ms | met (2.9 and 3.0 ms) | met (1.0 ms) |

N2 and N3 are met from the Mac in both runs, and T2's half was met by [#91](https://github.com/aacruzgon/muster/pull/91), so Gate 1 passes.

- **`ready` is the row with the least room.** `musterd` took 11.2 and 11.9 ms at p95 in the two runs, so the 9 ms between the CLI's p95s is on the Mac's side: the HTTP row moved by 5.6 ms too. The Mac's own share, the process and its connection over Wi-Fi, is 27 to 36 ms at p95. The same row on `lt19`, ten minutes after run 2, took 40.8 ms ([below](#information-rows-not-part-of-the-gate)), so three measurements of it are 38.6, 47.8 and 40.8 ms.
- **A page of 10 wouldn't buy room.** It halves the answer, but neither `musterd`'s time nor the CLI's changed measurably ([below](#information-rows-not-part-of-the-gate)).
- **The second run's estimate held.** It put `ready` from the Mac at about 45 to 50 ms at p95 with the rewrite and from the PC at about 15 ms ([below](#where-readys-time-goes-now)). The query turned out faster than its 8.9 ms probe, which was timed on a different seed: `musterd` spent 11 to 12 ms on the whole request.

### Information rows (not part of the gate)

From the Mac on `lt19`, 1,000 calls after 50 warm-ups each, from 17:12 to 17:21, with the PC's load at 0.2 to 1.1. The answer is the HTTP body's size. Times are in ms, as p50 / p95 / p99 / max, with the server's time for the CLI's requests.

| Command | Answer | HTTP | CLI | Server |
| --- | --- | --- | --- | --- |
| `ready --project lt19 --limit 10` | 6,539 bytes (10 tasks) | 22.2 / **30.5** / 42.7 / 148.7 | 32.2 / **39.3** / 54.8 / 275.2 | 10.9 / 11.5 / 13.7 / 94.0 |
| `ready --project lt19` (20 tasks, the default) | 11,989 bytes | 22.8 / **29.2** / 35.2 / 132.1 | 32.9 / **40.8** / 55.8 / 121.4 | 11.0 / 11.5 / 12.2 / 90.3 |
| `ready`, every project (20 tasks) | 12,642 bytes | 182.8 / **196.6** / 206.1 / 290.0 | 204.0 / **219.2** / 239.9 / 293.5 | 166.7 / 180.9 / 192.8 / 245.4 |

- **The page size doesn't matter at this scale.** Ten tasks instead of twenty saved 5.4 KB and nothing measurable in time: 1.5 ms at the CLI's p95, the other way at the HTTP p95, and the same in `musterd`.
- **`ready` across every project costs 181 ms in `musterd` at p95,** where the second run timed its query at 137.5 ms in SurrealDB. `READY_EVERYWHERE` still uses the `IN` form; that is [#102](https://github.com/aacruzgon/muster/issues/102), [fixed later](ready-everywhere.md) by reading each status in the index's order.

### Write stalls, third run

The stalls of [#101](https://github.com/aacruzgon/muster/issues/101) were still there, as in the second run ([below](#write-stalls-are-surrealdb-answering-late)), and weren't investigated further. In each Mac run, 30 and 33 of the HTTP-close group's 2,100 writes took more than 300 ms in `musterd` (at most 665 and 676 ms), the CLI-close groups had one each (492 and 619 ms), and the claim-and-release groups had none. They show in run 1's HTTP close p99 (497.6 ms) and run 2's server close maximum (619 ms), not in any p95 or any CLI row's p99. The PC's run had none in 8,400 writes. In the contention runs, 8 to 27 of each row's 590 to 800 writes stalled.

### Claims under contention, third run

`latency.py contend` was run as before ([below](#claims-under-contention-again)): `muster claim --project <p> --json` from the Mac, each claimer count on a fresh project, 400 claims per row quiet and 300 under release builds of `musterd` run back to back (`CARGO_BUILD_JOBS=8`, a throwaway target directory; three builds ended at 17:24:33, 17:25:11 and 17:25:46, while the loaded rows ran from 17:24:16 to 17:25:07). The rows now take only 5 to 28 seconds each, so the 10-second probes took 2 to 4 samples per row; a cargo build was seen in every probe of the loaded rows. Times are in ms.

| Claimers | PC | Client time | Busy | > 1 s | Server time of the won claims |
| --- | --- | --- | --- | --- | --- |
| 1 | quiet (load 0.5 to 0.6) | 32.6 / 42.8 / 503.5 / 508.8 | 0 of 400 | 0 | 8.8 / 10.2 / 482.2 / 488.0 |
| 2 | quiet (0.6 to 0.8) | 26.9 / 40.5 / 499.9 / 555.5 | 0 of 400 | 0 | 9.0 / 15.5 / 420.4 / 515.1 |
| 5 | quiet (0.7 to 0.8) | 29.4 / 322.0 / 556.3 / 843.8 | 11 of 400 (2.8%) | 0 | 12.2 / 187.1 / 542.4 / 626.6 |
| 10 | quiet (0.8 to 1.0) | 49.9 / 331.0 / 381.7 / 537.4 | 42 of 400 (10.5%) | 0 | 31.8 / 287.5 / 338.4 / 487.5 |
| 1 | builds (load 2.9 to 4.6) | 46.4 / 84.9 / 610.1 / 965.3 | 0 of 300 | 0 | 17.5 / 29.1 / 576.3 / 931.2 |
| 2 | builds (4.6 to 5.9) | 43.0 / 77.0 / 648.7 / 736.2 | 0 of 300 | 0 | 18.8 / 56.5 / 601.9 / 717.2 |
| 5 | builds (5.9 to 6.8) | 50.9 / 336.8 / 416.4 / 464.7 | 10 of 300 (3.3%) | 0 | 23.7 / 179.0 / 400.2 / 428.7 |

- **Busy fell to a quarter of the second run's or less.** Quiet, it was 0% with 2 claimers (4.2% in the second run, 0.25% in the first), 2.8% with 5 (19.0%, 11.8%) and 10.5% with 10 (42.2%, 35.5%). Under the builds it was 0% with 2 (4.3%, 4.3%) and 3.3% with 5 (19.7%, 16.7%). Each attempt reads its candidates inside its transaction, and that read now seeks the project's live tasks instead of its whole history, so the window for a conflict is narrower.
- **An uncontended `claim --next` takes 8.8 ms in `musterd`** at p50 (59 ms in the second run, 47 in the first), and 17.5 ms under the builds (91, 86).
- **No CLI call took more than 1 s,** quiet or loaded (the second run had 5 of 1,600 and 4 of 900; the first, 3 and 2). A call over 1 s of client time is the only kind whose 1 s attempt could have fired, so this count is an upper bound on the CLI's retries. The slowest claim inside `musterd` took 931 ms, under the builds; the store's 2 s budget was never near.
- **The p99s of 400 to 650 ms are the write stalls,** now that the read is short: 8 to 27 writes per row took over 300 ms in `musterd`, and an uncontended claim otherwise takes about 10 ms.
- The PC's load reached 6.8, and the Mac's reached 10.9 with 5 and 10 claimers, from their `muster` processes. [#90](https://github.com/aacruzgon/muster/issues/90)'s 27 to 100 wasn't reproduced.

## Second run: after the status index, with AirDrop off

**Second run's verdict: N3 met, N2 not.** The second run measured `e8715df`, with migration 0002's status index, on freshly seeded data at the same N4 scale, with AirDrop set to "No One" on the Mac. From the Mac, the CLI's p95 was 31 to 33 ms for `show`, 31 to 33 ms for claim and 32 to 35 ms for close, so `show` met N2 and claim and close met N3. `ready` was 106 to 107 ms, against N2's 50 ms:

- **The Mac's Wi-Fi tail is gone.** With AirDrop off, the CLI's p95 for `show`, claim and close fell from 105 to 116 ms to 31 to 35 ms.
- **In-project `ready` was slower than the first run measured.** At p95, `musterd` spent 57 to 61 ms on it, up from 48 to 54 ms. Both runs used the same seed generator on separate databases. On one database, the audit found the status index neutral or faster. The `IN` form still read every task key in the project. The equality-pair probe took 8.9 ms, and a proxy estimated `ready` from the Mac at about 45 to 50 ms at p95 with the rewrite. [Query plans and timings](#where-readys-time-goes-now)

### Conditions and versions

| | Mac (client) | PC (server, and second client) |
| --- | --- | --- |
| Machine | Apple M3 Pro, macOS 27.2.1, Wi-Fi (`en0`), AirDrop set to "No One" | AMD Ryzen 7 5800X, 62 GB, Debian 13, wired |
| Software | `muster` built `--release` from `e8715df`, rustc 1.99.1, Python 3.15.2 | `musterd` and `muster` built `--release` from `e8715df`; SurrealDB `4.0.1 for linux on x86_64`; Python 3.13.5 |
| Path | Tailscale, direct to `192.168.40.89:41641` (no relay), as in the first run | |

- **The server** was started as the first run's was ([the start script](#the-start-script)), under `~/gate1-rerun` on ports 18171 and 7171, with `define-users`' statements sent to `/sql` as root. `musterd admin migrate` applied `0001_init` and `0002_task_status_first`, so the database was at schema 2. Both processes were stopped by their recorded pids afterwards, and the directory was deleted.
- **The data** was the first run's, made the same way. `latency.py seed` from the PC built `tp01` to `tp04` (500 tasks each), then `lt01` to `lt50` (10,000 each): 1,049,750 writes in 27.2 minutes with 16 workers. The data directory was 4.9 GB, and SurrealDB's resident size was 716 MiB.
- **Projects.** Mac run 1 used `lt01` to `lt06` and run 2 used `lt07` to `lt12`. The PC's run used `lt13` to `lt18`. The query timings used `lt20`, which no run touched, and the contention runs used `lt21` to `lt30`, each claimer count on a fresh project. `ready` was timed on each run's first project.
- **The Mac's link.** 600 pings 50 ms apart to the PC's LAN address were sent before and after each Mac run. 0 to 1.7% came back after more than 20 ms, with a p95 of 5.2 to 7.0 ms; the first run saw 9 to 12%. The only cluster was one burst before run 2, 12 pings in 0.6 s with a maximum of 149 ms. AWDL's every-524 ms pattern didn't come back.
- **Load.** The PC's load was 0.3 to 1.3 during the measurement runs, and the Mac's was 1.6 to 4.9. No CI job (`Runner.Worker`) or cargo build was seen in any 10-second probe of any run, except the deliberate builds of the [loaded contention runs](#claims-under-contention-again).
- **The tool** sends a write's headers and body in one write, as of this run ([below](#write-stalls-are-surrealdb-answering-late)).

### Results

Each command was run 1,000 times after 50 untimed warm-ups, as in the first run, with the same paths: **HTTP** is the request alone, **CLI** is the `muster` process, and **Server** is `musterd`'s `latency_us` for the CLI's requests (from the Mac) or the HTTP ones (from the PC). Times are in ms, as p50 / p95 / p99 / max, over the calls that succeeded.

**From the Mac.** Run 1 ran from 14:03 to 14:10 and run 2 from 14:20 to 14:27 (America/Toronto, 2026-12-09).

| Command | Path | Run 1 | Run 2 | Target (p95) |
| --- | --- | --- | --- | --- |
| `ready` | HTTP | 66.4 / **72.9** / 83.8 / 135.2 | 72.8 / **83.1** / 107.6 / 176.3 | 50 |
| `ready` | CLI | 86.1 / **105.8** / 201.1 / 425.2 | 93.0 / **106.6** / 134.6 / 285.5 | 50 |
| `ready` | server | 53.7 / 56.7 / 65.1 / 115.1 | 56.7 / 59.6 / 69.2 / 102.4 | |
| `show` | HTTP | 14.3 / **19.7** / 57.1 / 183.5 | 14.7 / **22.3** / 31.7 / 53.7 | 50 |
| `show` | CLI | 21.7 / **31.6** / 52.2 / 101.1 | 22.5 / **32.5** / 46.9 / 90.3 | 50 |
| `show` | server | 4.9 / 5.2 / 5.7 / 57.7 | 4.9 / 5.2 / 6.0 / 73.4 | |
| claim | HTTP | 12.9 / **18.3** / 33.5 / 122.5 | 13.2 / **18.1** / 29.6 / 85.5 | 100 |
| claim | CLI | 25.5 / **31.1** / 48.6 / 99.1 | 26.3 / **33.4** / 40.2 / 100.5 | 100 |
| claim | server | 3.4 / 3.8 / 5.7 / 71.0 | 3.4 / 3.7 / 4.8 / 74.5 | |
| close | HTTP | 15.4 / **23.6** / 496.7 / 697.4 | 15.8 / **23.1** / 54.5 / 526.1 | 100 |
| close | CLI | 26.0 / **31.7** / 46.4 / 100.2 | 27.0 / **35.4** / 69.4 / 128.4 | 100 |
| close | server | 4.0 / 5.1 / 20.6 / 76.5 | 4.0 / 5.2 / 5.8 / 72.5 | |
| CLI start (`muster --version`) | | 2.7 / 2.9 / 3.5 / 16.1 | 2.7 / 2.9 / 3.4 / 13.8 | 20 (N9) |

Run 2's HTTP claim row was taken again at 14:28. The first time, the clock guard refused 78 of its 1,000 claims ([below](#the-clock-guard-tripped-twice)). One of run 2's CLI closes was refused the same way, so that row has 999 timed successes.

**From the PC.** The run went from 14:28 to 14:31, on the server host.

| Command | HTTP | CLI | Server | Target (p95) |
| --- | --- | --- | --- | --- |
| `ready` | 58.5 / **60.8** / 62.3 / 71.7 | 60.4 / **62.7** / 64.2 / 105.8 | 58.2 / 60.5 / 62.0 / 71.4 | 50 |
| `show` | 4.9 / **5.2** / 5.3 / 5.5 | 6.2 / **6.5** / 6.7 / 6.8 | 4.7 / 4.9 / 5.1 / 7.1 | 50 |
| claim | 3.3 / **3.5** / 3.7 / 21.2 | 4.7 / **4.9** / 5.1 / 5.7 | 3.1 / 3.3 / 3.4 / 21.0 | 100 |
| close | 5.6 / **6.7** / 7.0 / 42.4 | 5.4 / **6.4** / 6.7 / 23.7 | 5.4 / 6.5 / 6.8 / 42.1 | 100 |
| CLI start | | 0.9 / 1.0 / 1.0 / 1.0 | | 20 (N9) |

### The two runs side by side

p95 in ms, two Mac runs each (the first run's runs 1 and 3, the second run's runs 1 and 2), and the PC's one run:

| Command | Path | First run, Mac | Second run, Mac | First run, PC | Second run, PC | Target |
| --- | --- | --- | --- | --- | --- | --- |
| `ready` | CLI | 160.3, 160.5 | **105.8, 106.6** | 50.0 | **62.7** | 50 |
| `ready` | HTTP | 132.5, 137.0 | 72.9, 83.1 | 48.0 | 60.8 | |
| `ready` | server | 53.7, 49.8 | 56.7, 59.6 | 47.6 | 60.5 | |
| `show` | CLI | 106.6, 105.2 | **31.6, 32.5** | 6.6 | 6.5 | 50 |
| `show` | HTTP | 22.2, 29.7 | 19.7, 22.3 | 5.1 | 5.2 | |
| claim | CLI | 111.5, 107.3 | **31.1, 33.4** | 5.0 | 4.9 | 100 |
| claim | HTTP | 25.3, 24.6 | 18.3, 18.1 | 3.4 | 3.5 | |
| close | CLI | 111.5, 116.0 | **31.7, 35.4** | 6.3 | 6.4 | 100 |
| close | HTTP | 37.3, 102.5 | 23.6, 23.1 | 6.5 | 6.7 | |
| CLI start | | 2.9, 2.9 | 2.9, 2.9 | 1.0 | 1.0 | 20 (N9) |

### Against the targets

| Target | From the Mac (CLI) | From the PC (CLI) |
| --- | --- | --- |
| N2 `ready` < 50 ms p95 | **missed** (106 to 107 ms; 73 to 83 over HTTP) | **missed** (62.7 ms; 60.8 over HTTP) |
| N2 `show` < 50 ms p95 | met (31.6 to 32.5 ms) | met (6.5 ms) |
| N3 claim < 100 ms p95 | met (31.1 to 33.4 ms) | met (4.9 ms) |
| N3 close < 100 ms p95 | met (31.7 to 35.4 ms) | met (6.4 ms) |
| N9 CLI start < 20 ms | met (2.9 ms) | met (1.0 ms) |

N3 is met and N2 isn't, so Gate 1 doesn't pass, and the roadmap's Gate 1 line stays unticked.

### Where `ready`'s time goes now

`ready` costs the same from the PC as `musterd`'s own time plus 2 ms, so the miss is in the store. Run as root against `lt20` on the PC, by SurrealDB's own `time` (the median of 7 runs after one untimed run, steady within a few ms), with the first run's figures beside it:

| Query | Rows | Second run | First run |
| --- | --- | --- | --- |
| `READY_IN_PROJECT` with `status IN [...]` | 200 | **58.0 ms** | 44.3 ms |
| the same without the graph fields | 200 | 54.2 ms | 41.3 ms |
| `SELECT id ... WHERE project = $project AND status IN ['open', 'in_progress']` | 550 | 53.1 ms | 22.1 ms |
| `SELECT id ... WHERE project = $project AND status = 'open'` | 550 | 2.6 ms | 2.1 ms |
| `SELECT id ... WHERE project = $project` (all 10,000) | 10,000 | 31.4 ms | 29.3 ms |
| `READY_IN_PROJECT` with `((project = $project AND status = 'open') OR (project = $project AND status = 'in_progress'))` | 200 | **8.9 ms** | |
| `CANDIDATES_IN_PROJECT` with `status IN [...]`, a page of 5 | 5 | 55.2 ms | |
| the same with the equality pairs | 5 | 4.4 ms | |
| `READY_EVERYWHERE` as written | 200 | 137.5 ms | |

- **The second run's plan read the whole project's history.** With `status IN [...]` and migration 0002, `EXPLAIN` of `READY_IN_PROJECT` showed a `BitmapAnd` of `task_status` at `[project:lt20]` (all 10,000 project keys) and a `BitmapOr` of `task_status_first` at `['open']` and `['in_progress']` (every project's live keys). Before 0002, the first run's plan read all 10,000 project keys and filtered them. `CANDIDATES_IN_PROJECT` used the same plan in each run.
- **The equality pairs read only the project's live tasks.** The planner uses a `UnionIndexScan` of `task_status` at `[project:lt20, 'open']` and `[project:lt20, 'in_progress']`. The audit reproduced the new plan and checked that both queries return the same pages as the `IN` form. [#100 audit](https://github.com/aacruzgon/muster/pull/100#issuecomment-7565062557)
- **The Mac's share once the query is fast.** From the Mac, the CLI's `ready` takes about 50 ms more than `musterd`'s time at p95, and its answer is 12 KB (20 tasks). As a proxy for `ready` with a cheap query, `muster list --project tpNN --status open --json` was timed 1,000 times from the Mac after 50 warm-ups. That answer is 17 KB, from a 500-task project, with 4.5 / 4.9 ms of server time at p50 / p95. It took **31.7 / 39.7 / 64.0 / 179.4 ms**. Adding the rewrite's ~9 ms puts `ready` from the Mac at roughly 45 to 50 ms at p95: within N2, but only just. From the PC it would be about 15 ms. The [third run](#third-run-after-the-equality-pair-rewrite) measured it with the rewrite: 38.6 and 47.8 ms from the Mac, and 13.0 ms from the PC.

### Write stalls are SurrealDB answering late

The tool now sends the headers and the body in one write and sets `TCP_NODELAY` explicitly, though `http.client` already set it ([above](#write-stalls-from-the-mac-open)). The stalls didn't go away. In Mac run 1, 38 of the HTTP-close group's 2,100 writes (its untimed claims included) took 455 to 700 ms inside `musterd`, and one took 1.7 s. They fell throughout that group's 53 seconds and in no other group: the CLI closes had one of 293 ms, and the claim-and-release groups had none. They show in the HTTP close row's p99 (497 ms), not in any p95 or CLI row. What they are:

- **Not the network.** While 400 HTTP closes ran from the Mac, `ss -tin` polled `musterd`'s port on the PC every few milliseconds. In every stalled connection the PC's kernel already held the whole request, in one segment (`data_segs_in:1`; 383 bytes for a claim, 501 for a close), and `musterd` had sent nothing (`bytes_sent:0`) for 450 to 650 ms. Nothing was retransmitted. Over each Mac run, the PC's kernel counters show 5 and 60 retransmitted segments out of about 590,000 sent, and no retransmission timeouts. (The audit's Mac-side check, `netstat -s -p tcp`, prints only zeros on macOS 27 without root, so it wasn't available.)
- **`musterd` is waiting for SurrealDB.** A second poll added `musterd`'s WebSocket to SurrealDB. At the start of each stall, `musterd` sent a small frame (67 bytes) to the database. Nothing came back for 420 to 470 ms; then the answer arrived, and the HTTP reply went out.
- **Not the close's report.** HTTP claims followed by closes, alternately with and without a report, stalled alike: 3 of 220 each. The claims before them stalled too.
- **Not the Mac. Pacing.** The same claim-then-close loop from the PC had no stall in 880 writes back to back. With a 10 ms pause before each request it had 3 of 440, and with 25 ms pauses 16 of 440 (3.6%), at 466 to 486 ms each. A request from the Mac waits for a new connection over Wi-Fi, which spaces its requests out. The first run's check from the PC found one stall in 11,000 writes, some of them 20 and 50 ms apart; which requests those were isn't recorded, so why it saw almost none isn't explained here.

Which SurrealDB request waits, and why for about 470 ms, is still open. The PC's loop with 25 ms pauses reproduces it in under a minute against a throwaway server. Run there with SurrealDB's log at `debug` or with the SDK's RPC trace (`RUST_LOG=surrealdb=trace` on `musterd`), it should name the request. It doesn't affect N2 or N3 at p95, since 1 to 2% of writes meet it. It is a likely share of `claim --next`'s tail below.

### Claims under contention, again

`latency.py contend` was run as in the first run ([below](#claims-under-contention-issues-90-and-94)). Each claimer count started on a fresh project. For the loaded rows, fresh release builds of `musterd` (`CARGO_BUILD_JOBS=8`, a throwaway target directory) ran back to back for the whole window, because one build takes only 35 s on the PC. A first attempt with a single build was discarded, since the build ended during the two-claimer row. Times are in ms.

| Claimers | PC | Client time | Busy | > 1 s | Server time of the won claims |
| --- | --- | --- | --- | --- | --- |
| 1 | quiet (load 0.2 to 0.8) | 90.8 / 112.9 / 791.8 / 813.1 | 0 of 400 | 0 | 59.1 / 62.8 / 754.2 / 782.2 |
| 2 | quiet (0.8 to 1.5) | 92.9 / 618.8 / 721.0 / 1,681.6 | 17 of 400 (4.2%) | 3 | 60.0 / 479.3 / 665.7 / 697.0 |
| 5 | quiet (1.5 to 2.1) | 199.2 / 688.7 / 773.9 / 1,477.3 | 76 of 400 (19.0%) | 2 | 138.6 / 606.7 / 701.2 / 911.5 |
| 10 | quiet (2.1 to 3.2) | 517.9 / 703.2 / 738.9 / 830.8 | 169 of 400 (42.2%) | 0 | 235.9 / 636.9 / 693.5 / 720.5 |
| 1 | builds (load 3.6 to 6.5) | 123.6 / 161.6 / 699.3 / 736.3 | 0 of 300 | 0 | 91.2 / 102.2 / 641.2 / 703.2 |
| 2 | builds (6.4 to 7.7) | 131.2 / 794.6 / 875.2 / 2,117.2 | 13 of 300 (4.3%) | 1 | 96.7 / 706.0 / 802.0 / 985.2 |
| 5 | builds (7.7 to 9.8) | 308.5 / 844.7 / 974.1 / 1,712.2 | 59 of 300 (19.7%) | 3 | 218.8 / 709.2 / 809.1 / 875.8 |

- **Busy is more common than in the first run.** Quiet, it was 4.2% with 2 claimers (was 0.25%), 19.0% with 5 (was 11.8%) and 42.2% with 10 (was 35.5%). Under the builds it was 4.3% with 2 (the same) and 19.7% with 5 (was 16.7%). Each attempt reads its candidates inside its transaction, and that read now takes 55 ms where it took about 45, so the window for a conflict is wider.
- **An uncontended `claim --next` takes 59 ms in `musterd`** (47 ms in the first run), and 91 ms under the builds (86). A claim by id takes 3 to 4 ms.
- **No claim reached 1 s inside `musterd`.** The slowest took 985 ms, and the store's 2 s budget was never near. The CLI's 1 s attempt fired on 5 of 1,600 calls quiet (the first run had 3) and 4 of 900 under the builds (2).
- **The one-claimer p99 of 750 ms** comes from single slow claims of 640 to 800 ms inside `musterd`. That fits the stalls above, since one claimer's calls are spaced out by the CLI's start and the close between them, but it wasn't checked call by call.
- The PC's load reached 9.8. #90's 27 to 100 wasn't reproduced.

### The clock guard tripped twice

At 19:24:55 and 19:26:45 UTC, during Mac run 2, the guard found the clock 1 ms behind the newest versionstamp (`by: PT0.001S`, `lag_is_lower_bound: false`), and refused writes for 1.0 s each time. That is [#98](https://github.com/aacruzgon/muster/issues/98), the bug found by #97's audit. It happened twice in the 71 minutes `musterd` ran, both within two minutes. The first made 78 of run 2's timed HTTP claims Busy, so that row was taken again. The second made one CLI close Busy.

## First run (65bb840)

**First run's verdict: not met.** From the Mac, the CLI's p95 is 160 ms for `ready`, 105 to 107 ms for `show`, 107 to 112 ms for claim and 111 to 116 ms for close. N2 asks for under 50 ms for reads and N3 for under 100 ms for writes. Two causes account for the misses, and neither is the CLI's start, which takes 2.8 ms:

- **`ready` scans the whole project in the store.** `musterd` spends 48 to 54 ms on it at p95, against a 50 ms budget, because SurrealDB 4.0.1 uses only the `project` prefix of the `task_status` index. It reads all 10,000 of a project's tasks, closed ones included, on every call ([below](#where-readys-time-goes)).
- **The Mac's Wi-Fi link adds up to about 90 ms to the tail.** Server-side, `show`, claim and close take 5 to 10 ms at p95. The Mac's radio leaves the network's channel for about 90 ms in every 524 ms for Apple's peer-to-peer Wi-Fi (AWDL, which AirDrop keeps on), and a packet sent or due in that window waits for its end ([below](#the-macs-network)).

From the PC, which is wired, `show`, claim and close meet their targets by 7 times or more (5.0 to 6.6 ms at p95). `ready` is at 48.0 ms over HTTP and 50.0 ms through the CLI: N2 asks for under 50 ms, so the CLI misses by a hair.

The other half of the gate, T2's claim-race and racing-link tests against the real server, was met by [#91](https://github.com/aacruzgon/muster/pull/91). Issues [#90](https://github.com/aacruzgon/muster/issues/90) and [#94](https://github.com/aacruzgon/muster/issues/94) were measured alongside, [below](#claims-under-contention-issues-90-and-94).

### Environment

| | Mac (client) | PC (server, and second client) |
| --- | --- | --- |
| Machine | Apple M3 Pro, macOS 27.2.1 | AMD Ryzen 7 5800X (16 threads), 62 GB, Debian 13, kernel 6.12.118 |
| Network | Wi-Fi (`en0`), then Tailscale 1.106.3, direct to the PC (`direct 192.168.40.89:41641`, no relay) | Wired (`enp5s0`), Tailscale 1.106.3 |
| Software | `muster` built `--release` from 65bb840, rustc 1.99.1 | `musterd` and `muster` built `--release` from 65bb840; SurrealDB `4.0.1 for linux on x86_64` |

**The path is Tailscale's.** `musterd` binds only a Tailscale address or `127.0.0.1` (`check_bind_address`), and it identifies a peer by Tailscale WhoIs, so a client can't reach it over the LAN address. At home, Tailscale carries the traffic directly over the LAN, as [Topology](../topology.md#addresses-and-ports) says, so there was only one path to measure. For scale: 200 pings from the Mac averaged 11.4 ms to the PC's LAN address and 12.5 ms to its Tailscale address, with maxima of 94 and 98 ms.

### The server

SurrealDB and `musterd` were started by hand ([script](#the-start-script)) under `~/gate1-latency` on the PC, on ports that nothing else uses. Nothing touched the deployment's paths, ports or units, and no `sudo` was needed.

- **SurrealDB** ran on `127.0.0.1:18171` with the unit's capability flags and cache sizes ([Operations](../operations.md#services-on-the-pc)), on a throwaway `surrealkv://` directory. The root user came from the environment.
- **The users** were defined as `define-users` defines them, with the same statements, sent as root. `musterd admin define-users` reads the root password only from `/etc/muster/root.pass`, which would have needed `sudo`.
- **`musterd admin migrate`** was run, then `musterd serve`, bound to `100.99.23.103:7171` with `allowed_peers = ["alans-macbook-pro-1", "acruzdebian"]`. The machine tokens for `mac` and `pc` were in the throwaway directory. So were `HOME` (for migrate's export) and `XDG_RUNTIME_DIR` (for the admin socket and its lock), and so was `CREDENTIALS_DIRECTORY`.
- **The namespace and database were `muster`/`main`,** which both binaries fix. They were in a server and data directory of their own, which was deleted afterwards.

#### The data: N4's scale

`latency.py seed` ([Testing](../testing.md#client-side-latency)) built 50 projects (`lt01` to `lt50`) of 10,000 tasks each, N4's 500,000 tasks, through the API from the PC: 1,049,750 writes in 26.5 minutes with 16 workers. Four 500-task trial projects (`tp01` to `tp04`) were made before them. Each project holds:

- 50 epics, with 10 children each;
- 9,450 tasks closed with a report, and the newest 500 open, of which 50 are blocked by another open task, leaving 450 ready;
- 995 notes, with bodies and titles of random words for the search indexes.

N4 is the scale the targets must hold at. Tasks are never deleted, so a project only grows, and `ready`'s cost turned out to depend on a project's whole history. A smaller seed would have hidden that. Afterwards the data directory was 4.9 GB, and SurrealDB's resident size was 707 MiB. It grew to about 1.0 GB during the measurement, above the 768 MiB that N9 gives it; that is for Phase 4's load test.

#### Conditions

Every run sampled both machines' load averages every 10 seconds and checked whether a CI job (`Runner.Worker`) or a cargo build was running on the PC. No CI job overlapped any run. All three main runs were on a quiet PC (load 0.1 to 1.2). The Mac's load was 1.5 to 4.8, from its own desktop work. The only deliberate load was the one release build for the [loaded contention runs](#claims-under-contention-issues-90-and-94). `musterd` was restarted with `RUST_LOG=info,muster_store=debug` before run 3, to look for store retries ([below](#write-stalls-from-the-mac-open)). None were logged, so that logging added nothing to any request.

### Results

Each command was run 1,000 times after 50 untimed warm-up calls. `ready` is scoped to one project. `show` reads a random task among 60,000. Claim is by id, and close is with the claim's token. **HTTP** is the request alone, from Python on a new connection, as each CLI process makes one. **CLI** is the real `muster` process, the time a user waits. **Server** is `musterd`'s own time for the CLI's requests (from the Mac) or the HTTP ones (from the PC), from its access log (`latency_us`), a lower bound. For the Mac's HTTP closes it was 5.7 / 7.1 / 504.1 / 547.1 and 5.6 / 7.3 / 424.1 / 568.8: the [write stalls](#write-stalls-from-the-mac-open). Times are in ms, as p50 / p95 / p99 / max.

#### From the Mac

Run 1 started at 10:38 and run 3 at 11:12 (America/Toronto, 2026-12-09), with the PC's load at 0.1 to 0.9.

| Command | Path | Run 1 | Run 3 | Target (p95) |
| --- | --- | --- | --- | --- |
| `ready` | HTTP | 65.3 / **132.5** / 145.5 / 201.5 | 65.0 / **137.0** / 149.7 / 175.3 | 50 |
| `ready` | CLI | 84.2 / **160.3** / 174.7 / 237.3 | 83.7 / **160.5** / 171.8 / 213.1 | 50 |
| `ready` | server | 51.0 / 53.7 / 68.4 / 135.3 | 47.1 / 49.8 / 63.4 / 115.6 | |
| `show` | HTTP | 13.9 / **22.2** / 102.5 / 114.7 | 15.2 / **29.7** / 106.9 / 130.7 | 50 |
| `show` | CLI | 25.1 / **106.6** / 116.3 / 167.8 | 24.3 / **105.2** / 115.0 / 143.8 | 50 |
| `show` | server | 5.0 / 6.0 / 6.6 / 61.5 | 4.9 / 5.8 / 6.4 / 76.7 | |
| claim | HTTP | 13.9 / **25.3** / 104.7 / 151.3 | 13.3 / **24.6** / 102.3 / 112.7 | 100 |
| claim | CLI | 30.4 / **111.5** / 126.1 / 154.4 | 27.9 / **107.3** / 118.7 / 164.9 | 100 |
| claim | server | 3.5 / 5.0 / 5.8 / 68.8 | 3.4 / 4.8 / 6.1 / 69.7 | |
| close | HTTP | 16.6 / **37.3** / 523.2 / 709.0 | 16.4 / **102.5** / 500.7 / 641.3 | 100 |
| close | CLI | 29.8 / **111.5** / 121.0 / 288.3 | 30.2 / **116.0** / 124.5 / 193.0 | 100 |
| close | server | 4.1 / 10.1 / 40.0 / 126.3 | 4.0 / 5.6 / 7.5 / 75.7 | |
| CLI start (`muster --version`) | | 2.8 / 2.9 / 3.5 / 17.6 | 2.7 / 2.9 / 3.7 / 13.6 | 20 (N9) |

#### From the PC

Run 2 started at 10:50 (close at 10:53), with the PC's load at 0.4 to 1.2. Its client is on the server host, so its network is the local Tailscale address.

| Command | HTTP | CLI | Server | Target (p95) |
| --- | --- | --- | --- | --- |
| `ready` | 45.7 / **48.0** / 48.8 / 107.1 | 47.6 / **50.0** / 50.7 / 90.6 | 45.4 / 47.6 / 48.4 / 106.7 | 50 |
| `show` | 4.9 / **5.1** / 5.2 / 7.4 | 6.2 / **6.6** / 6.8 / 7.3 | 4.7 / 4.9 / 5.0 / 7.2 | 50 |
| claim | 3.3 / **3.4** / 3.5 / 4.4 | 4.7 / **5.0** / 5.4 / 9.7 | 3.1 / 3.2 / 3.3 / 4.8 | 100 |
| close | 5.5 / **6.5** / 6.9 / 7.1 | 5.3 / **6.3** / 6.7 / 47.3 | 5.3 / 6.3 / 6.7 / 6.9 | 100 |
| CLI start | | 0.9 / 1.0 / 1.0 / 1.0 | | 20 (N9) |

`ready` across every project (no `--project`, all 500,000 tasks) took 407 to 451 ms over HTTP from the PC in 8 calls.

#### Against the targets

| Target | From the Mac (CLI) | From the PC (CLI) |
| --- | --- | --- |
| N2 `ready` < 50 ms p95 | **missed** (160 ms) | **missed** (50.0 ms; 48.0 over HTTP) |
| N2 `show` < 50 ms p95 | **missed** (105 to 107 ms; 22 to 30 over HTTP) | met (6.6 ms) |
| N3 claim < 100 ms p95 | **missed** (107 to 112 ms; 25 over HTTP) | met (5.0 ms) |
| N3 close < 100 ms p95 | **missed** (111 to 116 ms; 37 to 103 over HTTP) | met (6.3 ms) |
| N9 CLI start < 20 ms | met (2.9 ms p95) | met (1.0 ms) |

### Where the time goes

#### Where `ready`'s time goes

`ready --project` runs `READY_IN_PROJECT` (`crates/muster-store/src/read.rs`) in a read-only transaction. Run as root against `lt20`, on the PC, its variants took this long in SurrealDB, by the database's own `time` (7 runs each, steady to within a millisecond; a round trip over HTTP adds about 11 ms of sign-in):

| Query | Rows | SurrealDB's time |
| --- | --- | --- |
| `READY_IN_PROJECT` as written (`status IN ['open', 'in_progress']`, the graph fields, `ORDER BY`, `LIMIT 200`) | 200 | 44.3 ms |
| the same without the graph fields | 200 | 41.3 ms |
| the same without `ORDER BY` | 200 | 43.7 ms |
| `SELECT id ... WHERE project = $project AND status IN ['open', 'in_progress']` | 550 | 22.1 ms |
| `SELECT id ... WHERE project = $project AND status = 'open'` | 550 | **2.1 ms** |
| `SELECT id ... WHERE project = $project` (all 10,000) | 10,000 | 29.3 ms |

`EXPLAIN` shows why: `IndexScan` on `task_status` with `access: [project:lt20]`, then a `Filter` with `status INSIDE ['open', 'in_progress'] AND ...`. The planner uses only the index's first column when the second is an `IN`. So every `ready` reads every task the project ever had, and an equality on `status` reads only the open ones. Neither the graph fields nor the sort are the cost. The scan grows with a project's history, since tasks are never deleted, so `ready` gets slower as a project ages. A claim with no id (`claim --next`) reads the same candidates, so it pays the same scan, on every attempt.

Migration `0002_task_status_first` adds the status-led index. The [second run](#second-run-after-the-status-index-with-airdrop-off) re-measured Gate 1 with it. [Data model](../data-model.md#the-task-status-index)

A local check on the Mac used SurrealDB 4.0.1 with SurrealKV, a 10,000-task project with 500 open, 50 in progress, 50 blocked and 9,400 closed, and a second 2,000-task project with the same proportions. Each cell is median database execution time in milliseconds over 20 runs after four warmups. The index build took about 0.09 s for the 12,000 rows.

| Store query | Before | After |
| --- | ---: | ---: |
| `READY_IN_PROJECT` | 22.57 | 6.92 |
| `READY_EVERYWHERE` | 17.49 | 3.61 |
| `CANDIDATES_IN_PROJECT` | 21.44 | 4.58 |
| `CANDIDATES_EVERYWHERE` | 15.91 | 2.21 |
| `DUE` | 4.44 | 0.30 |
| `HELD` | 4.53 | 0.45 |
| `TASKS_IN_PROJECT`, filtered by status | 24.26 | 24.24 |
| `TASKS_EVERYWHERE`, filtered by status | 21.14 | 21.46 |

At N4's 50 projects, the second run measured `READY_IN_PROJECT` at 58.0 ms, slower than the first run's 44.3 ms. Those timings came from separately seeded databases. On the same scratch database with API-like write history, the audit measured 35.4 ms with the index and 34.2 ms without it. On the seed without write history, it measured 11.9 ms with the index and 32.2 ms without it. [Second run](#where-readys-time-goes-now) · [#100 audit](https://github.com/aacruzgon/muster/pull/100#issuecomment-7565062557)

#### The Mac's network

Server-side, `show`, claim and close take 5 to 10 ms at p95 from the Mac. The rest of the CLI's 105 to 116 ms is the link:

- **The tail is in TCP's connect, not in `muster`.** `curl` to the PC's own web server on port 80, which isn't Muster, showed the same thing over 300 runs. Over the Tailscale address, curl's total was 15.5 / 88.2 / 101.8 ms (p50 / p95 / p99), with its connect alone at 9.3 / 18.7 / 91.6 ms. Over the LAN address the total was 10.4 / 35.6 / 100.8 ms. `curl` and `muster show` run alternately had the same tail: curl 112.7 ms at p95 and `muster` 81.2 ms.
- **The Mac's radio is away from the network for about 90 ms in every 524 ms** (found by the PR's audit, 2026-12-09, 11:40 to 12:00, on the LAN addresses, so without Tailscale). Pings 10 ms apart, from the Mac to the PC and from the PC to the Mac alike, came back late 9 to 12% of the time, in runs of falling delays (92, 77, 63, 48, 33, 18, 7 ms) that began every 0.52 s: packets held during an absence and released together at its end. Spacing the pings 20, 50, 100, 200 or 500 ms apart changed nothing (11 to 13% over 30 ms). The late TCP connects to the PC's port 80 fell at one phase of a 524 ms period. 524 ms is 512 TU, the period of Apple's peer-to-peer Wi-Fi schedule; the Mac's log (`wifip2pd`) shows AWDL's channel sequence with slots on channels 149 and 6 while the network is on 157, and AirDrop's advertisement (`_airdrop`, from `sharingd`) as what keeps AWDL on.
- **It isn't power saving, and idle isn't the cause.** Power saving would delay only traffic to the Mac, and a ping every 10 ms would keep the radio awake; neither holds, and with a background ping every 10 ms, 37% of connects took over 30 ms. The link of the tail to idle time is a rate effect: requests sent back to back meet one absence among many requests, requests spaced out meet it more often. A connect and `HEAD` to the PC's port 80 took over 30 ms in 1% of back-to-back calls, 7.5% with 20 ms pauses and 14 to 15% with 50 to 200 ms pauses. The earlier runs here, at 20 and 50 ms pauses, show the same thing.
- **What it costs.** A call that meets an absence waits up to about 90 ms, so a single request's p95 carries roughly 60 to 70 ms of it. While it lasts, nothing from the Mac meets N2's 50 ms at p95, and N3's 100 ms is met only by a call that takes under about 30 ms otherwise. Without it, the Mac's back-to-back HTTP rows (`show` 22 to 30 ms, claim 25 ms at p95) and the PC's rows put `show`, claim and close by the CLI at an estimated 20 to 40 ms, within N2 and N3; `ready` would still miss until its query is fixed.
- **The CLI's own start is 2.8 ms** on the Mac and 0.9 ms on the PC. The rest of its time over the HTTP row, about 10 ms at p50, is spawning the process and the same connection.

#### Write stalls from the Mac (open)

`musterd`'s `latency_us` starts once a request's headers are in (`access_log`, `crates/musterd/src/lib.rs`), before the handler reads the body, so it includes the time the body takes to arrive. Python's `http.client`, which the HTTP rows use, sends the headers and the body in two writes with Nagle's algorithm on, so the body waits for the PC's ACK of the headers; the CLI's `ureq` sets `TCP_NODELAY`.

**Corrected by the second run:** Nagle's algorithm wasn't on. `http.client` sets `TCP_NODELAY` itself when it connects (Python 3.9.6, 3.13.5 and 3.15.2 alike), so the body went at once, in a second segment. The tool now sends the headers and the body in one write anyway. The stalls stayed with one write, so they weren't the cause, and the first run's HTTP write tails weren't inflated by it. The second run found where the stalls come from ([below](#write-stalls-are-surrealdb-answering-late)).

Between 1% and 10% of writes from the Mac, depending on the run, took around 400 ms (340 to 640 ms) inside `musterd`. That shows in the server-side p99 of the HTTP closes (424 to 504 ms) and in the HTTP close row's p99, and it makes up most of `claim --next`'s tail ([below](#claims-under-contention-issues-90-and-94)). In run 1 it came in one window of about a minute; in the contention runs it came throughout. It isn't the cause of any p95 miss above, but it is unexplained:

- **It doesn't happen from the PC.** Over 11,000 writes from the PC as a client, back to back and with 20 ms and 50 ms pauses, had one stall, of 419 ms. It doesn't depend on whether the request's headers and body go in one write or two (400 notes each way: 38 and 37 stalls).
- **Not WhoIs.** A probe asking `tailscaled` about the Mac's address every 50 ms answered within 0.7 ms throughout 28 stalls, and every request asks it, with no cache.
- **Not the store retrying.** With `RUST_LOG=muster_store=debug`, no commit conflict, retry or new session was logged during 300 closes that had stalls.
- **Not SurrealDB working in the background.** Its CPU time barely moved while idle. The clock guard's `SHOW CHANGES` read, every second, takes 30 µs in the database.

What remains is the remote path: Tailscale on the PC (WireGuard in `tailscaled`, user space) and what `musterd` waits for between a request's headers and its answer. A packet capture on the PC during a run from the Mac would settle it: `sudo tcpdump -i tailscale0 -w /tmp/gate1.pcap 'tcp port 7171'`. It wasn't taken here, since it needs `sudo`.

The second run settled it without `sudo`, and the answer is neither of these. The PC's kernel already held each stalled request whole, and `musterd` was waiting for SurrealDB's answer. It also happens from the PC, once requests are spaced out ([below](#write-stalls-are-surrealdb-answering-late)).

#### The clock guard tripped once

While the PC was the client, at 15:53:03 UTC, the guard found the clock 1 ms behind the newest versionstamp (`by: PT0.001S`, `lag_is_lower_bound: false`). It refused writes for 1.05 s, until its next reading. It happened once in the 80 minutes `musterd` ran, which held the seed's 26 minutes of steady writes and every run. The refused writes were exit 5, as designed, and 1,041 timed closes in that second were Busy, so that part of run 2 was taken again. A lag of 1 ms with no step looks like the guard taking its `now` just before a commit stamped a moment later reached the feed. If so, it can refuse writes for a second under steady load without any clock having moved. Nothing here checked the clock itself, so that cause is a reading, not a finding.

### Claims under contention (issues #90 and #94)

`latency.py contend` ran 1, 2, 5 and 10 claimers from the Mac at once. Each ran `muster claim --project <p> --json` in a loop, a claim with no id, so the CLI's own 1 s attempt and its retries applied. Each closed what it won, until 400 claims (300 under load) had been made. Every claimer count started on a fresh project with 450 ready tasks. "Busy" is exit 5. "> 1 s" is claims whose whole CLI call took longer than the CLI's per-attempt timeout. Times are client-side in ms (p50 / p95 / p99 / max), over every call, Busy ones included.

| Claimers | PC | Client time | Busy | > 1 s | Server time of the won claims |
| --- | --- | --- | --- | --- | --- |
| 1 | quiet (load 0.2 to 0.9) | 78.9 / 445.1 / 716.8 / 808.3 | 0 of 400 | 0 | 47.0 / 394.2 / 585.7 / 617.1 |
| 2 | quiet | 104.1 / 374.6 / 593.3 / 764.5 | 1 of 400 (0.25%) | 0 | 58.3 / 314.4 / 535.1 / 733.0 |
| 5 | quiet | 206.2 / 664.8 / 885.2 / 1,190.3 | 47 of 400 (11.8%) | 3 (0.75%) | 124.3 / 531.6 / 734.8 / 837.6 |
| 10 | quiet | 379.9 / 656.3 / 751.5 / 815.3 | 142 of 400 (35.5%) | 0 | 194.6 / 549.2 / 632.8 / 664.6 |
| 1 | one release build (load 3 to 8) | 116.8 / 200.7 / 591.1 / 776.2 | 0 of 300 | 0 | 86.0 / 94.9 / 549.7 / 709.3 |
| 2 | one release build | 122.9 / 724.6 / 880.5 / 906.6 | 13 of 300 (4.3%) | 0 | 89.3 / 539.4 / 749.6 / 791.9 |
| 5 | one release build | 230.8 / 682.3 / 953.2 / 1,432.5 | 50 of 300 (16.7%) | 2 (0.7%) | 134.1 / 536.3 / 676.9 / 772.7 |

- **No claim took 1 s in `musterd`.** The slowest was 838 ms, so the store's 2 s budget was never near. The 5 calls over 1 s (of 2,500) were a slow claim plus the network.
- **A single uncontended `claim --next` takes 47 ms in `musterd`, 86 ms under the build.** That is mostly the `ready` scan above. Its tail is the [write stalls](#write-stalls-from-the-mac-open). A claim by id takes 3 to 5 ms.
- **Busy is common from 5 claimers up:** 11.8% quiet and 16.7% under one build, and 35.5% with 10 claimers. Each attempt reads the candidates with that ~45 ms scan inside its transaction, so the window in which another claimer's commit makes it conflict is wide, and five candidates are used up quickly. [Concurrency](../concurrency.md#retries-and-timeouts)'s "0 busy in 8,000 race claims" (P0.5) doesn't hold for `claim --next` at N4's scale on 4.0.1.
- The PC's load here was at most 8. The 27 to 100 that #90 describes from CI and agent workers was not reproduced, since it couldn't be without disturbing other work.

### The start script

The script, run on the PC as `sh pc-start.sh`, with its pids recorded and both processes stopped by those pids afterwards. It is kept here for a rerun, not installed anywhere:

```sh
G=$HOME/gate1-latency; REPO=$HOME/Github/muster; SURREAL=$HOME/.local/opt/surreal-4.0.1/surreal
umask 077; mkdir -p "$G/data" "$G/cfg" "$G/state" "$G/run" "$G/home"
for f in root musterd admin backup; do openssl rand -hex 24 | tr -d '\n' > "$G/cfg/$f.pass"; done
SURREAL_USER=root SURREAL_PASS="$(cat "$G/cfg/root.pass")" nohup "$SURREAL" start \
  --bind 127.0.0.1:18171 --no-defaults --log warn \
  --deny-net --deny-scripting --deny-arbitrary-query=guest,record \
  --deny-http=mcp,graphql,gql,key,signup,api,bucket \
  "surrealkv://$G/data/surreal?block_cache_capacity=134217728&max_memtable_size=67108864" > "$G/surreal.log" 2>&1 &
echo "surreal $!" >> "$G/pids"
# define-users' statements, as root (its root password file is fixed at /etc/muster/root.pass):
#   DEFINE NAMESPACE IF NOT EXISTS muster; USE NS muster; DEFINE DATABASE IF NOT EXISTS main STRICT; USE DB main;
#   DEFINE USER OVERWRITE musterd ON DATABASE PASSWORD '...' ROLES EDITOR DURATION FOR TOKEN 1h, FOR SESSION NONE;
#   ... and muster_admin (OWNER, admin.pass), muster_backup (VIEWER, backup.pass), sent to /sql as root
# machine tokens: openssl rand -hex 32 for mac and pc, their SHA-256 in $G/state/machine-tokens.toml
cat > "$G/cfg/musterd.toml" <<EOF
bind = "100.99.23.103:7171"
allowed_peers = ["alans-macbook-pro-1", "acruzdebian"]
machine_tokens = "$G/state/machine-tokens.toml"
database_url = "ws://127.0.0.1:18171"
database_user = "musterd"
EOF
export HOME="$G/home" XDG_RUNTIME_DIR="$G/run" MUSTER_SURREAL_BIN="$SURREAL"
"$REPO/target/release/musterd" --config "$G/cfg/musterd.toml" admin migrate
CREDENTIALS_DIRECTORY="$G/cfg" nohup "$REPO/target/release/musterd" --config "$G/cfg/musterd.toml" serve > "$G/musterd.log" 2>&1 &
echo "musterd $!" >> "$G/pids"
```

The Mac's client had its own `XDG_CONFIG_HOME`, with `config.toml` (`server = "http://100.99.23.103:7171"`, `machine = "mac"`) and the `mac` token, so `~/.config/muster` wasn't touched.
