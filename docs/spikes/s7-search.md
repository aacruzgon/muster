# S7: search performance at N4's scale

**Status: paused (2026-11-25), not finished.** The spike was stopped at the user's request partway through the synthetic corpus's query passes, so S7 can be finished in a quiet window: no CI jobs and no other agents on the PC. Until then **every latency here is provisional** (see Noise). Ranking agreement doesn't depend on load and is final for what it covers. No recommendation yet.

### Where it stands

**Done (synthetic corpus, 500,000 tasks, 1,039,563 notes):**

- the corpus, the 603-query set, the load, the stored `number` backfill;
- the checks (`results/syn-checks.json`), including the two findings below;
- query passes: `A75`, `A30`, `At2` (cold and warm, all 603 queries), `Af` (every 12th), `R`, `BR75-20/40/200/1000`, `BR30-200`, `BRt2-200` (all 603), `B75-20`, `B75-200` (every 6th), `B75-1000` (every 18th), `C200`, `C1000` (every 3rd), `0` cold (all 603), `0` warm and `0r` warm (every 3rd);
- the summaries: `results/syn-latency.csv`, `syn-quality.csv`, `syn-quality-per-query.csv`, and each pass's disk contention, `syn-pass-io.csv`.

**Left:**

1. synthetic: the passes `D1`, `D13`, `D12`, `D123` (D1 was stopped at 400 of its 603 queries and its partial files deleted);
2. synthetic: write cost, the compaction-lag burst, the 35-minute memory run, the full-text cache sizes (`run.sh writes`, `run.sh cache`);
3. the index sizes: 5 projects loaded under production's schema alone and with `st`, the disk compared;
4. the semantics test against `MemStore` (`tests/semantics.rs`; built, not yet run);
5. the realistic corpus: load (its corpus file and 603 queries exist), checks, query passes, the 30 hand-judged queries and their blind judging (`judge.py pool`, a judge, `judge.py score`);
6. the quiet-window rerun of every timing (`run.sh retime syn` and `real`);
7. the results tables, quality on the realistic corpus, memory, the ranked recommendation and the changes to `docs/data-model.md`, a migration 0002 and `muster-store`.

### To resume

Nothing is running and nothing lives in RAM: the store, the corpora, the GitHub cache, the hits and the build are all under `~/muster-scratch/s7` (19 GB, of which the synthetic store is 13 GB and the build 5 GB), and the results under `spikes/s7/results`. A reboot loses nothing. From `spikes/s7`, with `CARGO_TARGET_DIR=~/muster-scratch/s7/target` (`run.sh` sets it):

```sh
cargo build --release                       # if the build dir was cleaned
./run.sh bench syn                          # the rest of the synthetic list: D1, D13, D12, D123 (done passes are skipped)
./sequence.sh                               # then, in order: writes and memory, cache sizes, index sizes,
                                            # the semantics test, the realistic load, checks, passes, hand queries
python3 -I judge.py pool                    # the blind pool for the judge; judgments to results/real-judgments.json
python3 -I judge.py score
./run.sh retime syn && ./run.sh retime real # in the quiet window: every timing again, cold and warm
python3 -I summarize.py syn; python3 -I summarize.py real; python3 -I pass_io.py syn; python3 -I pass_io.py real
```

`run.sh retime` runs every approach's timing pass again as `qcold` (after a restart) and `qwarm`, recording each run's I/O stall (`/proc/pressure/io`, `some avg10`, the last CSV column). The fast approaches (`A75`, `A30`, `At2`, `R`) run all 603 queries; the slow ones are capped per cell (9 cells): `0` at 10, `0r`, `D1`, `D13`, `D12` and `D123` at 5 (`0r`, `D1`, `D13` and `D12` on the synthetic corpus only), `B75-*` at 3, `C*` at 5 (synthetic only), `Af` at 4, about 3 hours a corpus. A pass already done (its `done` line in `run.log`) is skipped, so a stopped rerun resumes.

### Noise

The PC was shared throughout: other repositories' CI (Cassandra jobs from 07:22 to 09:52 UTC, Muster's CI twice) and other agents' test loops kept the load average at 12 to 40, and the NVMe's writes at times waited about a second. `results/syn-pass-io.csv` gives each pass's mean and highest I/O stall. Passes with a mean above 20 % are flagged: `A30` cold (25 %), `At2` cold and warm (62 %, 68 %), `Af` (64 %), `R` (84 %), `BR75-20`, `BR75-40`, `BR75-200` (56 to 77 %) and `BRt2-200` (24 %). `A75`'s passes saw 2 to 11 %; today's `0` passes 6 to 8 %.

### Provisional results so far (synthetic)

| Approach | Scope | p50 | p95 | max | over 2 s | overlap@20 with today |
|---|---|---:|---:|---:|---:|---:|
| `0` today, cold | all projects | 7.3 s | 39 s | 53 s | 363 of 603 | 1 |
| `0` today, cold | one project | 0.30 s | 1.15 s | 1.9 s | 0 | 1 |
| `0r` (today's statements), warm, server's share | all projects | 7.4 of 7.8 s | 34 of 37 s | | | 1 |
| `A75`, cold | all projects | 22 ms | 84 ms | 193 ms | 0 | 0.32 |
| `A75`, cold | one project (token) | 16 ms | 75 ms | 197 ms | 0 | 0.54 |
| `A30`, warm | all projects | 28 ms | 106 ms | 1.1 s | 0 | 0.35 |
| `At2`, warm (62–68 % I/O stall) | all projects | 47 ms | 918 ms | 6.8 s | 10 | 0.37 |
| `R` in memory, warm (84 % I/O stall) | all projects | 7.7 ms | 140 ms | 257 ms | 0 | 1 (all 1,206 runs identical to `0`) |
| `B75-200` (every 6th) | all projects | 7.9 s | 39 s | 85 s | 64 of 101 | 0.47 (`BR75-200` on all 603: 0.45) |
| `BR75-1000` (B's answer at M = 1,000) | all projects | | | | | 0.60 |
| `C200` (every 3rd) | all projects | 1.5 s | 43 s | 77 s | 93 of 201 | 0.83 (134 of 201 fell back to D123) |

What these already show, load aside:

- **Today's search is dominated by the server.** For today's statements the server's own time is about 94 % of the client's (`0r`); the client's decode is 78 ms at the median for about 179,000 rows. Slimmer rows (`D1`) can't save much; the D passes will say how much.
- **A is two orders of magnitude faster** across all projects and doesn't grow with the commonest word's hits, but on random Zipf text its ranking agrees poorly with today's (overlap@20 0.32 across all projects): the two formulas weigh length and the title very differently, and synthetic text has no topics for either to find. The realistic corpus and the hand judgments are what can say whether A's results are sensible.
- **There is no cheap exact re-rank on 4.0.1 at this scale.** `FROM task WHERE id IN $ids AND title @1@ $w` plans as a `FullTextScan` of every hit of the word with an id `Filter`, so it costs as much as today's statement for that word; `FROM task:x, task:y WHERE ...` (a `RecordIdScan`) returns `search::score` as null. So B and D's rarest-first idea cost about what today does. B with M = 200 and its re-score timed on the server is p50 7.9 s.
- **An exact in-memory index (R) is fast and exact**, at about 365 MB of postings for this corpus (+457 MB RSS in the client process) and a 23 s build from the corpus file; what that would cost the architecture is for the finished report.


## Setup

### The machine and the server

- **Machine.** acruzdebian, the PC that runs production (16 cores, 62 GiB, one NVMe). It was shared throughout: other agents' builds and the CI runners kept the load average at 12 to 27, and the NVMe at times at 95 % utilisation with writes waiting up to about a second (`iostat`, `/proc/pressure/io`), from processes not ours. Every number here carries that noise; the RSS samples also record the I/O pressure.
- **SurrealDB.** 4.0.1 (`~/.local/opt/surreal-4.0.1/surreal`), one server at a time, started by `spikes/s7/server.sh` with production's flags (`docs/operations.md`, "Services on the PC"), on SurrealKV on disk, with production's sizes (`block_cache_capacity=134217728&max_memtable_size=67108864`), in a user scope with `MemoryMax=768M` (`systemd-run --user --scope`; the user manager applied it: `systemctl --user show` read `MemoryMax=805306368`). Each server's pid was recorded and it was stopped by that pid.
- **Loading** ran on relaxed settings (`S7_LOAD=1`: an 8 GiB cap, a 1 GiB cache, a 256 MiB memtable and `sync=never`), because under production's settings the bulk load stalled: SurrealKV hit its L0 file limit (`Write stall: L0FileLimit (12 >= 12)`), commits waited on fsync behind the CI's writes, and the load fell from 115 to about 10 tasks a second. Nothing was measured on those settings: after the load the server was restarted on production's settings and every measurement waited for the full-text indexes to catch up (`INFO FOR INDEX`: not queued, not compacting, nothing pending).
- **Client.** The `s7` binary (`spikes/s7`, release build), over WebSocket on loopback, signed in as `musterd` (editor), as production's store connects.

### The data

| | Synthetic (`syn`) | Realistic (`real`) |
|---|---|---|
| Projects × tasks | 50 × 10,000 | 50 × 10,000 |
| Notes | 1,039,563 (2.08 a task) | TODO |
| Text | Zipf (s = 1) over 30,000 made-up words; title 3–9 words, body 15–120, a note 5–50 | GitHub issues and pull requests of surrealdb, cargo, tokio and rust-analyzer (54,836), comments as notes (91,246), sampled with replacement |
| Notes per task | exponential, mean 2.5 floored (about 2), at most 50; every 997th task has 50 | the issue's own comments (1.66 on average; the API stops at 30,000 comments a repository, so later issues have fewer) |
| Commonest word | `bababa`, in 99.5 % of tasks | `the`, in 74 % |
| Corpus file | 484 MB | 586 MB |

- The realistic corpus keeps an issue's title, cuts its body at 2,000 bytes and a comment at 1,000 (at a word), drops HTML comments (issue templates), and perturbs each sample: its body's sentences shuffled and in three cases of ten one dropped, its comments shuffled. Each issue appears about nine times across the 50 projects. The downloaded text was only stored and indexed.
- **Schema.** Production's, applied by `muster_store::migrate` as `muster_admin`, plus three combined fields, each with a FULLTEXT index of its own, defined before the load so every index was built by the writes:
  - `st = [project token, title, body, every note's body]`, `BM25(1.2,0.75)`: approach A;
  - `st_b3`, the same, `BM25(1.2,0.3)`;
  - `st_t2 = [token, title, title, body, notes...]`, `BM25(1.2,0.3)`: the title counted twice.
  The project token (`zqk` + the key's bytes as letters + `q`, `zqkhaadq` for `p0`) is one term through the `words` analyzer (checked by `search::analyze` at setup). It adds one term to every document's length, the same for all.
- **Loading.** Tasks and notes were written by root in batches of 100 (a `FOR` statement each), as S6's scale test loads; through the store, a task at a time with its event and idempotency record, would have taken many hours. The store's own writes are timed separately (Writes).

### The queries

`results/<corpus>-queries.json`: 603 queries a corpus, 67 in each of nine cells, 1, 2 or 3 words by rare, mixed or common words, so each class (each word count, each frequency band) has 201. Each query is run within its project and across all projects, so each scope has 603 runs a pass and each class at least 201.

- A query's words come from one task (seeded), so it has a hit in that task's project and across all.
- Bands by document frequency: rare 0.02 % to 0.5 % of tasks, medium 1 % to 10 %, common 25 % or more. Rare is every word rare; common every word common, with the commonest word in a third of them; mixed is one medium word, or a rare and a common one, or a rare, a medium and a common one.
- The synthetic corpus has only about 40 common words, so its one-common-word cell repeats some queries.

### Timing

- From the client, around the whole call: round trips, server work, transfer and decode. `server_ms` is the sum of the statements' own times as the server reports them (`with_stats`).
- **Cold** is the first pass after a restart of the server (its caches empty; the OS page cache is not dropped, which needs root), **warm** the second pass straight after.
- k = 20 throughout.

## The five checks, and two findings they turned up

`spikes/s7/src/checks.rs`, results in `results/syn-checks.json` (and `real-checks.json`).

1. **`EXPLAIN` shows `topk_pushdown: score`** for every top-k shape the prototypes time: A's three fields across all projects, A within a project by its token, C's title-or-body union and C's notes. It is absent, as expected, from A within a project by `AND project = $project` (`Af`), from `ORDER BY s DESC, id`, from today's no-limit statements, and from B's and D's `id IN $ids` re-scoring (a `RecordIdScan` and a `Filter`, which is what they should be).
2. **Compaction had caught up before every pass**: each server start waited until every full-text index's `INFO FOR INDEX` read not queued, not compacting, nothing pending (`load::wait_compaction`). After a restart that took 10 to 80 s on the loaded synthetic store.
3. **Every timed statement is read-only**: all are `SELECT`s, the store's through `SurrealStore::read`.
4. **RSS under 768 MiB**: see Memory.
5. **#7471**: a multi-word `@@` left in a `Filter` (`st @1@ $text AND project = $project`, and `id IN $ids AND st @1@ $text`) returned no row lacking a word: 0 of 61 rows, checked against the corpus text.

**Finding 1: a bound `LIMIT` loses pushdown.** `ORDER BY s DESC LIMIT $limit`, with the limit as a bound parameter, plans a `Sort` with no `keep` over a `FullTextScan` with no `topk_pushdown`; `LIMIT 20` written into the statement keeps it. The prototypes first bound the limit, and their first plans showed no pushdown. The store would have to format k (and B's and C's M) into the statement text, from an integer, never from user text.

**Finding 2: `id.id` keeps pushdown but does not order ties.** The research's tie-break, `ORDER BY s DESC, id.id`, keeps `topk_pushdown`, but ties come out in the scan's (insertion) order, not by id: on 60 crafted rows with one score, `LIMIT 5` returned `p1-13, p1-10, p2-16, p10-9, p2-7`. On the real query set, 70 of 216 pushed-down top 20s differed from a full sort by (score, id), all at equal scores. `id.id` here reads back as the record id itself, and no form of the id as a sort key (`id`, `record::id(id)`, an alias) keeps pushdown. **A stored field does**: `ORDER BY s DESC, project, number`, with `number` a stored copy of the task's number, keeps `topk_pushdown`, and then all 216 pushed-down top 20s equalled the full sort (37 of them with a tie across the cut at 20), and the crafted rows came back in id order at every k from 1 to 60. `project` is a `record<project>`, which orders by its key's string, as `TaskId` does. So adopting A means a stored `number` field on `task` (a migration and a backfill; 500,000 rows took 8.5 minutes in batches of 10,000, with no full-text re-indexing).

## The approaches

Prototyped in `spikes/s7/src/search.rs` and `memindex.rs`; production's code paths are untouched (approach `0` calls `muster_store`'s own `Store::search`).

| Name | What it does | Ranking |
|---|---|---|
| `0` | Today: `Store::search`, three statements a word (title, body, notes), no limit, intersected and ranked in Rust | exact (the approved rule) |
| `0r` | Today's statements sent by the spike with per-statement server times, ranked as `0` | exact |
| `D1` | `0r` with `SELECT VALUE [id, search::score(1)]` arrays instead of objects | exact |
| `D13` | `D1` with every word's and field's statement at once, each on its own connection (12) | exact |
| `D12` | `D1` with the rarest word first (estimated by a `LIMIT 1000` id scan per field), the other words re-scored only on its hits with `id IN $ids`, in batches of 5,000 | exact |
| `D123` | `D12` with its statements concurrent | exact |
| `A75` | `SELECT id, search::score(1) AS s FROM task WHERE st @1@ $text ORDER BY s DESC, project, number LIMIT 20`; within a project the project's token is one more word | one BM25(1.2, 0.75) over `[title, body, notes...]` |
| `A30` | `A75` on `st_b3` | BM25(1.2, 0.3) |
| `At2` | `A75` on `st_t2` | BM25(1.2, 0.3), title counted twice |
| `Af` | `A75` within a project by `AND project = $project` instead of the token: no pushdown | as `A75` |
| `B<f>-<M>` | A's top M on field f, then today's exact scores for those M tasks by `id IN $ids` per word and field, ranked by the approved rule | exact within A's top M |
| `BR<f>-<M>` | B's answer computed with R's exact scores instead of the server's re-score: for B's quality on every query (its time is not B's) | as B |
| `C<M>` | per word, a title-or-body union top M (`title @1@ $w OR body @2@ $w ORDER BY s1 + s2 DESC LIMIT M`, pushed down) and the notes' top M, intersected in Rust; `D123` when fewer than 20 survive | approximate |
| `R` | an in-memory inverted index in the client process, built from the corpus, with SurrealDB 4.0.1's own BM25 per field (`Bm25` in `surrealdb-idx`: smoothed idf, `tf′ = 1 + ln tf`, k1 = 1.2 as an `f32`, b = 0.75) and the approved rule | exact |
| `E` | two tiers: within a project `0` (or D), across projects A or B | from the tables |

- Every approach's words are production's: split at whitespace, each word once by its stem (`muster_store` asks `search::analyze`; the prototypes use the same Snowball stemmer in Rust, which agrees on the generated queries' plain words).
- A, B, C and R don't apply production's rule for a word the analyzer splits (`p0-2` must match as a whole in one field): A's `@@` asks for each of its terms anywhere in the task. The generated queries have no such word.
