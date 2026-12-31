# `ready` and `claim --next` across every project at N4's scale (#102)

Measured on 2026-12-12 on the PC, on a scratch SurrealDB, for [#102](https://github.com/aacruzgon/muster/issues/102). Gate 1 judged N2's `ready` per project, by the user's decision of 2026-12-09, and left `ready` across every project (no `--project`, `READY_EVERYWHERE`) and `claim --next` with no project (`CANDIDATES_EVERYWHERE`) to this issue, to be fixed before Phase 4's load test. The [Gate 1 record](gate-1-latency.md#information-rows-not-part-of-the-gate) timed the first at 137.5 ms in SurrealDB and 181 ms in `musterd` at p95.

**Verdict.**

- **The time went to the sort.** Both queries read every live task of every project, 27,500 at N4's scale, through `task_status_first`, so that they could sort them by priority, age and id before the `LIMIT`. The index held a status's tasks by project, so the `LIMIT` couldn't stop the scan. Fetching each live task's record is the cost, about 6 µs each. The graph fields (`<-blocks<-task.status`, `<-parent_of<-task.defer_until`) are computed after the `LIMIT`, for the page's rows only, and cost nothing measurable. Without its `ORDER BY` the query took 6.9 ms, not 171 ms.
- **The fix: the index in `ready`'s order, read a status at a time.** Migration `0008_task_status_order` redefines `task_status_first` as `(status, priority, created_at)`. The record id is the last key of every index entry, so the index holds each status in exactly `ORDER BY priority, created_at, id`. Each live status is now read on its own, and SurrealDB 4.0.1 reads that status's prefix in the index's order and stops at the page, with no `Sort`. The two pages are merged in the same query, as its two `FROM` targets, then the same order, `LIMIT $page START $start`.
- **`ready` across every project: 131.8 to 17.0 ms. `claim --next` with no project: 116.0 to 2.6 ms.** Medians of SurrealDB's own time at N4's scale, with CI running on the PC. Both now answer the same rows as before, which the tests check at every offset. In-project `ready` is unchanged at 7.4 ms.
- **Target: N2's 50 ms.** The proposal is that N2 judge `ready` across every project as it judges `ready` in one project: under 50 ms at p95 at N4's scale. `requirements.md` now says so, and that is a decision for the user. `musterd` adds 3 to 4 ms to the query, as it does in one project (query 7 to 9 ms, `musterd` 11 to 12 ms in the Gate 1 record), so about 20 ms is expected in `musterd`. This was not measured through `musterd`; Phase 4's load test measures `ready` both ways.

## Conditions

- **The server.** SurrealDB 4.0.1 on `127.0.0.1:21573`, in a transient user unit (`systemd-run --user`, `Nice=10`), with the deployment unit's capability flags, block cache and memtable sizes, on a throwaway `surrealkv://` directory under `~/m5-ready`. The root password was random, and SurrealDB got it from the environment. No `musterd` was run. The unit was stopped by its name afterwards, and the directory deleted. Nothing touched 7070 or 8000.
- **The schema.** Migrations `0001` to `0007` were sent to `/sql` as root, a request per part, as the runner sends them. `0008`'s statement was sent the same way after the "before" timings.
- **The data.** Written straight in SurrealQL, as root, in four minutes, where `latency.py seed` took 26 through the API: 50 projects, `lt01` to `lt50`, of 10,000 tasks each, in the seed's proportions ([Gate 1](gate-1-latency.md#the-data-n4s-scale)). Each project holds 50 open epics, 9,450 tasks closed in a second transaction after being created open, and 500 open tasks of which 5 are `in_progress` with an hour's lease and 50 are blocked by another open task. Each epic has ten children (25,000 `parent_of` edges and 2,500 `blocks` in all). Priorities, kinds and 0 to 2 labels of 6 are drawn as the seed draws them. There are no notes. Live, across every project: 27,250 `open` and 250 `in_progress`, 27,500 in all. Agents hold far fewer claims than 250 at N4 (20 agents at once), so the `in_progress` page here costs more than it would.
- **Timing.** By SurrealDB's own `time` for the statement, as root over `/sql`, with `$labels = []`, `$now = time::now()`, a page of 200 and `START 0` unless a row says otherwise: one untimed run, then the median of 7 (where the time goes) or 11 (the results). The script, `time.py`, and the queries are in the worker's share folder, not in the repository.
- **Load.** Other projects' CI jobs ran on the PC throughout, with load 6 to 30. Each table's rows were timed one after another, under the same load. The "as written" row was 170.9 ms under the first table's load (10 to 13) and 131.8 ms under the second's (9 to 10), where Gate 1 timed 137.5 ms on a quiet PC.

## Where the time goes

Before the migration, with `task_status_first` on `(status, project, priority)`:

| Query | Rows | SurrealDB's time |
| --- | --- | --- |
| `READY_EVERYWHERE` as written (`status IN ['open', 'in_progress']`, graph fields, `ORDER BY`, `LIMIT 200`) | 200 | **170.9 ms** |
| the same, `START 2000` | 200 | 164.0 ms |
| the same without the graph fields | 200 | 167.6 ms |
| the same without `ORDER BY` (graph fields kept) | 200 | **6.9 ms** |
| `SELECT id, priority, created_at`, `ORDER BY`, `LIMIT 200` | 200 | 179.9 ms |
| `SELECT VALUE id ... WHERE status IN ['open', 'in_progress']` | 27,500 | 172.0 ms |
| `SELECT VALUE id ... WHERE status = 'open'` | 27,250 | 121.4 ms |
| `SELECT VALUE count() ... WHERE status IN [...] GROUP ALL` | 1 | 30.8 ms |
| `READY_EVERYWHERE` with `(status = 'open' OR status = 'in_progress')` | 200 | 187.5 ms |
| `CANDIDATES_EVERYWHERE` as written (a page of 50) | 50 | 153.8 ms |
| `READY_IN_PROJECT` (`lt20`), for comparison | 200 | 8.2 ms |

`EXPLAIN` of `READY_EVERYWHERE` gives `SelectProject` over `Limit` over `Sort` (`priority, created_at, id`) over `Filter` over a `UnionIndexScan` of `task_status_first` at `['open']` and `['in_progress']`. The projection, and with it the graph fields, sits above the `Limit`.

- **The sort's input is the cost, not the sort.** Sorting 27,500 rows of three fields took as long as sorting whole records, and reading the 27,500 ids alone, unsorted, took 172 ms. A count over the same prefix took 31 ms, so the index entries are cheap and the records behind them are not.
- **The graph fields cost nothing**, 3 ms of 171, because they are projected for the page's 200 rows only.
- **The equality-pair form doesn't help here.** It helped in one project because it seeks `[project, status]` instead of the project's whole history. Across every project both forms already read only the live tasks, and all of them.
- **A page further in costs the same,** since every page sorts every live task again.

## The fix and its plan

`DEFINE INDEX OVERWRITE task_status_first ON task FIELDS status, priority, created_at CONCURRENTLY` returned in 3 ms, and the index was `ready`, rebuilt over the 500,000 tasks, within 3 s. A separate new index of the same fields was tried first. It built in 1.0 s, and the planner then chose it over `task_status_first` for every query that seeks a status's prefix: the reaper's `DUE`, `expire-all`'s `HELD` and `tasks`' per-status reads. That would have left `task_status_first` as dead weight on every write. No query read its `project` column: every use seeks a status's prefix alone, and `ready` and claims in one project use `task_status`. So `0008` redefines it, and every plan that named it still does.

With the new definition, `WHERE status = 'open' AND kind != 'epic' AND ... ORDER BY priority, created_at, id LIMIT 200` plans as `SelectProject` over `Limit` over `Filter` over an `IndexScan` of `task_status_first` at `['open']`, with no `Sort`. That holds with the `id` tie-break or without it. `status IN ['open', 'in_progress']` still plans a `UnionIndexScan` and a `Sort`, since the union of two prefixes is not in order. So the store reads the two statuses apart:

```sql
SELECT * FROM  -- the graph fields moved up here in #345, below
  (SELECT ... FROM task WHERE status = 'open' AND ... ORDER BY priority, created_at, id LIMIT $upto),
  (SELECT ... FROM task WHERE status = 'in_progress' AND ... ORDER BY priority, created_at, id LIMIT $upto)
ORDER BY priority, created_at, id LIMIT $page START $start
```

`$upto` is `$start + $page`. The page is rows `$start` to `$upto` of the merged order. A row there has fewer than `$upto` rows of its own status before it, so it is among its status's first `$upto`, and the merge loses none. Against the old query, on this database at `START 1000`, the pages were equal. 4.0.1 plans the two targets as a `Union` of the two subqueries, each `Limit` over `Filter` over the `IndexScan`.

The pages were first merged with `array::concat((SELECT ...), (SELECT ...))`, which PR #335's audit found fails on a deep page: 4.0.1 refuses an array function's output that it counts at over 1 MiB, 56 bytes an element whatever the element holds, so a merge of more than about 18,700 rows answered `Output must not exceed 1048576 bytes` (here from about `START 18,275` for `ready`, with 250 tasks in progress). Two `FROM` targets have no such cap, and answer the same pages at every offset; `everywhere_pages_read_past_the_array_function_cap` checks it.

Two other ways were set aside. The first was two queries, merged and sorted in Rust: it is one more round trip per page, and it makes the store repeat SurrealDB's order of datetimes and record ids. The second was `ready` in each project in turn, which would take about 50 × 7 ms.

## Results

After the migration, under load 9 to 10, each row the median of 11:

| Query | Rows | Before (as written) | After |
| --- | --- | --- | --- |
| `READY_EVERYWHERE`, `START 0` | 200 | **131.8 ms** | **17.0 ms** |
| `READY_EVERYWHERE`, `START 200` | 200 | | 15.4 ms |
| `READY_EVERYWHERE`, `START 2000` | 200 | (164.0 ms in the first table) | 52.8 ms |
| `READY_EVERYWHERE`, labels `docs` and `ops` (about 1 task in 50 has both) | 200 | 118.4 ms | 51.4 ms |
| `CANDIDATES_EVERYWHERE`, a page of 50 | 50 | **116.0 ms** | **2.6 ms** |
| the `open` page alone, 200 rows with graph fields | 200 | | 5.4 ms |
| the `in_progress` page alone, 200 of the 250 | 200 | | 5.2 ms |
| `READY_IN_PROJECT` (`lt20`), unchanged | 200 | | 7.4 ms |

- **`ready` reads two pages of 200 and merges them.** The pages cost about 5 ms each and the merge about 5 ms more. `READY_PAGE` is 200, and `ready`'s default limit is 20, so a smaller page for the query across every project would cut its time further if it is ever needed. A claim reads two pages of 50.
- **A deep page or a rare label reads further.** Each page now reads `$start + $page` rows of each status, so the hundredth page of `ready` costs what the old query cost on every page. A label filter is applied after the index, so `ready --label docs --label ops` reads about 50 rows for each one it keeps. Both stay under 60 ms here, and both were slower before.
- **The migration's cost.** The `OVERWRITE` rebuilds the index, in under 3 s for 500,000 tasks on the PC, while `musterd` is stopped for the deploy.

## The graph fields, for the page only (#345)

Measured on 2026-12-12 on the PC for [#345](https://github.com/aacruzgon/muster/issues/345), from the audit of PR #335. The two status pages computed `<-blocks<-task.status` and `<-parent_of<-task.defer_until` for each of their `$upto` rows, up to twice `$start + $page` rows for a page of `$page`. Both queries across every project now name the graph fields in the outer `SELECT` (`id<-blocks<-task.status`, `id<-parent_of<-task.defer_until`), which 4.0.1 projects above the `Limit`: `SelectProject` over `Limit` over `Sort` over `Union`, and each status page projects `*, key` alone.

The paged reads with one `SELECT` (`READY_IN_PROJECT`, `CANDIDATES_IN_PROJECT`) already project above their `Limit`, so they read the graph fields for the returned rows only and are unchanged. `tasks`' queries read none.

The data is N4's, seeded as above, on a scratch SurrealDB 4.0.1 (`127.0.0.1:21747`, a transient user unit, the deployment unit's flags and limits), load 12 to 15. Each row is the median and p95 of 21 runs of SurrealDB's own time, the old and the new query one after the other:

| Query | Rows | Inside the status pages | Outer `SELECT` |
| --- | --- | --- | --- |
| `READY_EVERYWHERE`, `START 0` | 200 | 11.3 ms (p95 58.7) | 11.0 ms (p95 13.9) |
| `READY_EVERYWHERE`, `START 200` | 200 | 15.1 ms (p95 22.2) | 8.9 ms (p95 10.3) |
| `READY_EVERYWHERE`, `START 2000` | 200 | 53.1 ms (p95 57.8) | 20.6 ms (p95 22.1) |
| `READY_EVERYWHERE`, `START 10000` | 200 | 224.2 ms (p95 234.4) | 78.3 ms (p95 83.8) |
| `READY_EVERYWHERE`, labels `docs` and `ops` | 200 | 43.1 ms (p95 47.8) | 42.2 ms (p95 53.0) |
| `CANDIDATES_EVERYWHERE`, `START 0` | 50 | 2.9 ms (p95 4.8) | 2.2 ms (p95 2.6) |
| `CANDIDATES_EVERYWHERE`, `START 2000` | 50 | 56.7 ms (p95 130.1) | 33.5 ms (p95 37.4) |
| `READY_IN_PROJECT` (`lt20`), `START 0`, unchanged | 200 | | 8.4 ms (p95 11.6) |

Old and new answered the same rows on 335 pages compared across labels and offsets, and the tests compare them at every offset on a small seed. A very deep page still reads `$start + $page` records of each status, and a rare label reads many for each it keeps, so neither is flat.

The same server settled `0008`'s rerun: changing the definition rebuilt the index over 500,000 tasks in 1.7 s, and the same `DEFINE INDEX OVERWRITE` sent again answered `ready` at once, with no rebuild. The migration's comment now says so.

## A page from a cursor (#353)

Measured on 2026-12-24 on the PC for [#353](https://github.com/aacruzgon/muster/issues/353), on a scratch SurrealDB 4.0.1 in a transient user unit with the deployment unit's flags and `MemoryMax=1536M`. The data is N4's: 50 projects of 10,000 tasks, 27,500 of them live, with bodies of 10 to 80 words. **The PC was at load 30 to 69 from CI and other agents,** so the times are several times an idle server's; old and new ran one after the other, so the load fell on both alike.

**Real use does reach the deepest pages.** The notifier's scan at a start with no cursor reads every live task: 137 pages at N4. With `START`, that was one call of 137 pages, each reading every row before it again, under the store's 2 seconds. It ran out of time on every try, a try every 3 seconds, for as long as it was watched (45 s), and the notifier never started.

**The fix.** Each page starts from the last candidate of the page before. What follows it in a status is two ranges of `task_status_first`, the rest of its priority and the priorities after it, and 4.0.1 seeks both. The scan now also gives each page 2 seconds, not all of them together, as the export does: at this load even cheap pages came to more than 2 s in all. The same first start then finished its scan in under 8 s, with the search index being built.

SurrealDB's own time, median (max) of 11 runs:

| Query | `START` | From a cursor |
| --- | --- | --- |
| `READY_EVERYWHERE`, first page | 35 ms (44) | 46 ms (52) |
| after 2,000 candidates | 104 ms (111) | 54 ms (72) |
| after 10,000 | 371 ms (401) | 51 ms (62) |
| after 24,400 | 775 ms (870) | 38 ms (52) |
| `CANDIDATES_EVERYWHERE`, first page | 4.1 ms (4.8) | 4.3 ms (5.8) |
| after 2,000 candidates | 41 ms (45) | 5.8 ms (10) |
| after 10,000 | 155 ms (168) | 7.4 ms (11) |
| after 24,400 | 377 ms (437) | 3.8 ms (4.5) |

The first page of `ready` measured 10 ms slower. It has four ranges to plan where it had two, though the two of the cursor's own priority are empty; the claim's first page didn't move.

SurrealDB's anonymous memory (its cgroup's `anon`), from a restart, over calls of the page after 24,400:

| | Before | After | Grew by |
| --- | --- | --- | --- |
| `START`, 40 calls (two runs) | 175, 166 MiB | 580, 635 MiB | 405, 469 MiB |
| From a cursor, 40 calls (two runs) | 186, 55 MiB | 229, 105 MiB | 43, 50 MiB |
| From a cursor, 600 calls | 48 MiB | 107 MiB | 59 MiB |
| The first page, 600 calls | 30 MiB | 97 MiB | 67 MiB |

**What still isn't flat.** The index can't seek the id, so a page reads again the tasks of the cursor's priority and status created at its very instant: at most the 256 an import writes in one statement. A rare label still reads many rows for each it keeps. Within one project, `READY_IN_PROJECT` and `CANDIDATES_IN_PROJECT` still page with `START` over a sort of the project's live tasks, about 550 at N4: `task_status` doesn't hold `created_at`, so a cursor there needs another index.

## In the code

- `schema/migrations/0008_task_status_order.surql`, and `schema/expected.json` regenerated.
- `READY_EVERYWHERE` in `crates/muster-store/src/read.rs` and `CANDIDATES_EVERYWHERE` in `crates/muster-store/src/claim.rs`, both made of the ranges `live_ranges!` lists, and `LiveCursor` in `read.rs`. The claim's query reads the graph fields in its outer `SELECT`; `ready`'s reads the candidates' ids, and `READY_BY_ID` their fields.
- `status_index_tests.rs` checks that each range plans with no `Sort` or `START` and is sought from the cursor, that both queries' pages after every candidate are the old queries', with and without labels, and (#345) that a claim's graph fields are projected once, above the merge's `Limit`, and that `ready`'s ids query projects none. The `ORDER BY id` source check in `tests/read.rs` now checks a query's subqueries as statements of their own.
