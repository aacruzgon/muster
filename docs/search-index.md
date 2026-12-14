# The search index

`muster search` and `/v1/search` are to answer from a full-text index that `musterd` keeps itself, with [tantivy](https://github.com/quickwit-oss/tantivy), instead of SurrealDB's full-text indexes ([GitHub #455](https://github.com/aacruzgon/muster/issues/455), Muster task `muster-220`). [The S7 spike](spikes/s7.md) measured why: at N4 no search across every project for a common word answered within SurrealDB's 2 seconds, and those searches filled SurrealDB's memory; a tantivy index answered every one in milliseconds and found the same tasks. The user adopted it on 2026-12-14 with these decisions:

1. A tantivy index inside `musterd` replaces SurrealDB's full-text search, keeping today's results: the same tasks match, the analyzer makes the terms `fn::search_words` and the `words` analyzer make ([Stopwords](data-model.md#stopwords)), and the 500 cap, the 4 MiB text budget ([#432](https://github.com/aacruzgon/muster/issues/432)) and the timeout message ([#418](https://github.com/aacruzgon/muster/issues/418)) stay.
2. `musterd`'s write path hands each committed write to the indexer, so a search right after a write sees it. After a crash between the database's commit and the index's, and at every start, the index catches up from the change feed by [ADR 0004](decisions/0004-notifications-from-the-change-feed.md)'s overlap rule, or is built again; a restore removes it, as it removes the notifier's cursor; an import builds it again.
3. A task's notes are one field, with a cap on the note text indexed per task.
4. While the index builds, a search answers 503 with a message that says so.
5. The memory split (`1536M` for SurrealDB, `368M` for `musterd`) stays until Phase 4 measures SurrealDB without search; whether SurrealDB's own full-text indexes (0009, 0010) go is a later decision.

It lands in three pull requests: the index itself (`crates/muster-search`, [#456](https://github.com/aacruzgon/muster/pull/456)); `musterd`'s indexer, its write path and recovery; and the route switch, measured through `musterd` at N4. This page describes what is built so far and says which parts are still to come.

## The index

`muster-search` is a library crate that depends on `muster-core` only ([Repository layout](repository.md)). The index holds one document per task:

| Field | What | Indexed as |
| --- | --- | --- |
| `id` | The task's id, `lt01-57` | One term, to replace or remove the task's document |
| `project` | Its project's key | One term, to search one project; a fast field, to order ties |
| `number` | Its number | A fast field, to order ties |
| `title`, `body` | Its title and body | The analyzer's terms, with their frequencies |
| `notes` | Its notes, oldest first, a line each, up to the cap ([Notes](#notes)) | The same |

Nothing is stored but the terms, their frequencies and the two fast fields: no positions, no copy of the text. A search names its hits by the fast fields, and `musterd` reads the tasks themselves from SurrealDB, as it does today.

### The analyzer

The index's terms are SurrealDB's, made the same way, step by step (`muster_search::terms`):

1. **`fn::search_words`**: each run of characters that are neither letters nor digits becomes a space, then each stopword that stands as a whole word, in any case, becomes a space. These are the migration's two regexes, run by the `regex` crate, the engine SurrealDB 4.0.1 runs them with, so even its case folding (`ſuch` is the stopword `such`) and its word boundaries (a stopword next to `²` stands alone) are the same. Over 1 MiB, 0010's function reads the text in pieces, which reads as the regexes over the whole text but for a run of 131,072 letters and digits with no space in it; the index reads the whole text.
2. **The `blank` and `class` tokenizers**: the text is split at spaces, and each piece again where letters give way to digits or digits to letters. Since the stopwords went first, `the1` keeps `the` (its terms are `the` and `1`), `p0` is `p` and `0`, and `IPv6` is `ipv` and `6`: the differences the audit of #448 found in S7's prototype, which split first.
3. **`lowercase` and `snowball(english)`**: `to_lowercase`, then the English stemmer of `rust-stemmers` 1.2.0, the crate and version SurrealDB's filter calls.

The one difference is deliberate: tantivy drops a term over 65,530 bytes, which SurrealDB keeps, so the index cuts such a term to its first 65,530 bytes, at a character boundary, in the text and in a search alike. A search for a word that long then also finds a word with the same first 64 KiB.

Tests check this against SurrealDB itself (`crates/muster-store/tests/analyzer_terms.rs`): the index's terms equal `search::analyze('words', ...)`'s, in order, for the 44 inputs of the audits of 0009 and 0010, 14 cases of letters next to digits, every stopword alone and next to digits, 300 random texts and texts of 1 KB to 4 MiB. The analyzer has a version, `muster_search::FORMAT`: an index of another format is built again, so a change to the stopwords or the analyzer reaches every document.

### A search

A search reads its words as the store does ([Search](data-model.md#search)): the text split at whitespace, each word's punctuation made spaces, each word's terms by the analyzer; a word with no term (punctuation or stopwords only) is dropped, and a word whose terms an earlier one had (`Relays` after `relay`) counts once. A task matches when **every word** is in some field, a word's terms all in one field (`p0-2` matches only where `p`, `0` and `2` are in one field), as today.

Its score is the sum, over the words, of the BM25 score of each field the word matched in, and hits are ranked by score, the highest first, then by task id, as the store ranks them. tantivy's own top-k collector breaks a tie by where the documents lie in the index, so the index has a collector of its own: each segment keeps its best by score, then by the project key's ordinal in that segment's dictionary (which sorts as the keys do) and the number, and the segments' best are then sorted by score, key and number together. Ties are common in text as uniform as the load seed's.

The scores differ from SurrealDB's in three ways S7 recorded: a task's notes are one field, where SurrealDB scored its best single note; tantivy keeps a field's length in one byte, so BM25's length term is rounded; and it adds in `f32`. A fourth is tantivy's: until it merges segments, a replaced or removed document still counts in BM25's statistics (the number of documents, how many hold a term, their average length), where SurrealDB's indexes drop it at once, so writes to one task move the scores of others a little (`a_replaced_document_counts_in_the_scores_until_a_merge`). So the order of hits that score close together can differ from today's.

Each hit says where any of its words matched (`title`, `body`, `notes`), from a second pass over the hits only.

A test builds the index from the store's export of random corpora in two projects, of words where the analyzers could differ, and checks that every query, in every project and in each one, finds the tasks the store's search finds, matched in the same fields (`crates/muster-store/tests/search.rs`, `the_index_finds_what_the_store_finds`).

### Notes

A task's notes are one field (decision 3), so a document is replaced whole, and every write to a task reads its notes again. Notes are unbounded in number and each may be 4 MiB, so the index holds at most **1 MiB** of a task's notes (`NOTES_BYTES`): the oldest first, the note that crosses the cap cut where a word ends, and the later ones left out. A search then doesn't find a word that is only in a task's notes past its first MiB.

Notes as one field also change what matches in one case: a word the analyzer splits (`p0-2`, whose terms are `p`, `0` and `2`) matches a task whose notes hold its terms in two notes (`p0` in one, `2` in a later one), which SurrealDB, holding each note apart, doesn't match (`crates/muster-store/tests/search.rs`, `a_word_split_over_two_notes_matches_in_the_index_only`). A word of one term, and every word in a title or a body, match as they do today.

Why 1 MiB: indexing one document takes memory in proportion to its text, measured on the PC by indexing one task into N4's index in a process of its own (`measure notes`, below). The peak of the process (`VmHWM`), which held about 8 to 23 MiB before:

| Text | 1 MiB | 4 MiB | 8 MiB | 16 MiB |
| --- | --- | --- | --- | --- |
| Words from a vocabulary of 50,000 (prose) | 21 MiB | 32 MiB | 48 MiB | 79 MiB |
| A new word each time (the most terms) | 33 MiB | 90 MiB | 165 MiB | 303 MiB |
| A letter and a digit by turns (the most tokens) | 19 MiB | 31 MiB | 47 MiB | 79 MiB |

So prose costs about 4 MiB of memory a MiB of text, and text whose every word is new about 18 to 19 MiB a MiB, most of it tantivy's table of the document's terms. A task's body may be 4 MiB as well, so the largest document is 4 MiB of body and 1 MiB of notes: at most about 100 MiB at the peak, which `musterd` gets back after the commit, against about 165 MiB with a cap of 4 MiB. The cap is a decision for the user: 1 MiB here; the oldest notes kept rather than the newest.

An analyzer that made every token at once instead of one at a time took 140 MiB for 4 MiB of letters and digits by turns, two million tokens, before tantivy indexed any of it; the analyzer hands tantivy one term at a time.

### On disk

The index lives in a directory of its own, which holds one generation of it at a time, in a subdirectory named by the file `CURRENT` (`g1`, `g2`, ...). A build writes the next generation beside the current one, commits it, and then writes `CURRENT` again (a new file, synced, renamed over the old, and the directory synced), and removes the old generation. A build that stops part way, by a crash or an error, leaves the old index in place and serving; the next build removes what it left. tantivy's own lock refuses a second writer of the same generation, so a second `musterd` on the same directory fails to open it.

Each commit records the index's format and where in the change feed the index is (the position, the caller's text) in tantivy's commit payload. An index with no `CURRENT`, one whose generation is missing or damaged, or one of another format opens as one to build (`Opened::Build`); a commit's files that can't be read are a damaged index, which a build replaces.

At N4 the index is 27 MB, and a build needs twice that while the old generation is still there.

## Still to come

**`musterd`'s indexer, the write path and recovery** (the second pull request):

- **Where.** `search_index` in `musterd.toml`, by default `search` under `musterd`'s state directory (`~/.local/state/musterd/search`), which the hardened unit already lets it write ([Operations](operations.md)).
- **The write path.** An indexer task owns the writer. Each write that changes a task's text (create, edit, a note added, and the release, close and block that carry a note) hands the task's id to it after the database commits. It reads the task's title, body and notes (to the cap) again and replaces its document; it commits after each batch, which at N4's peak of 5 writes a second is a commit or so a second (13 ms at the median, below). A search first waits until the indexer has applied what was handed to it before the search arrived, so a search right after a write sees it.
- **Recovery.** At start `musterd` opens the index and catches up from the change feed from the position its last commit recorded, through the follower the notifier and `/v1/stream` share (`crates/musterd/src/feed.rs`), by ADR 0004's overlap rule: a versionstamp is taken when a commit starts, so a lower one can become visible after a higher one, and resuming from "the last stamp applied" would skip it. Re-indexing a task twice changes nothing, so reading the overlap again costs only time. With no index, another format, a damaged one, or a position older than the change feed's 30 days, it builds a new one from a paged read of every task and its notes, and then catches up from where the feed was before that read began.
- **Restore and import.** `musterd admin restore` removes the index directory, as it removes the notifier's cursor ([Backup and recovery](backup-and-recovery.md#restore)): an index from before the loss holds tasks the restored database doesn't. An import builds it again.

**The route switch** (the third, after the pull requests changing `routes/tasks.rs` for `muster-213` and `muster-214` are merged): `/v1/search` answers from the index, keeping the 500 cap, the 4 MiB text budget and the timeout message, and answers 503 with a problem saying the index is building while it builds, which the CLI's retry rules already cover (exit 6). It is measured through `musterd` at N4 on scratch servers: searches alone and 8 at once, the build, memory, and a write then a search.

## Measured

On 2026-12-13 on the PC, with `muster-search` itself, outside `musterd`: N4's text exported from a scratch copy of `~/scratch/m195/n4` (579,875 tasks, 600,507 notes, the load seed's text with stopwords), each step in a transient user unit at `Nice=10`, at load 10 to 19 from other workers' builds. The tool is `crates/muster-search/examples/measure.rs`; the records are in [Commands](#commands). Times leave out HTTP and `musterd`'s reads of the hits, which the third pull request measures.

| | Result |
| --- | --- |
| Build from nothing | 17 to 20 s, 27 MB on disk, the process's peak 67 MiB (with tantivy's writer memory at 32 MB; at 64 MB the peak was 103 MiB, in the same time) |
| Open | 1 to 2 ms; 21 ms with the index's pages dropped from the page cache |
| A write, its commit and a search that finds it | commit p50 13 ms, p95 21 ms, max 23 ms, 69 writes a second, every one found by a search right after |
| Memory while searching | 8 to 24 MiB resident, 3 to 6 MiB of it anonymous; the rest is the index's mapped files |

Searches, the median of 5 alone and of 8 at once (3 rounds), in milliseconds, `--limit 20`:

| Query | Every project, alone | Every project, 8 at once | `lt01`, alone | Every project, cold |
| --- | --- | --- | --- | --- |
| `relay outage` | 0.4 | 0.7 | 0.14 | 19 |
| `relay in the outage` | 0.4 | 0.7 | 0.11 | |
| `watchdog` | 0.14 | 0.2 | 0.08 | |
| `outage radio` | 3.1 | 5.7 | 0.26 | |
| `radio` | 3.4 | 6.6 | 0.31 | |
| `radio anchor` | 10.9 | 20.3 (max 20.6) | 0.55 | 25 |
| `lease claim` | 11.0 | 20.0 (max 20.4) | 0.55 | 63 |
| `zebra` | 0.06 | 0.11 | 0.06 | |
| `radio anchor lease claim parser buffer` | 30.5 | 53.6 (max 55.6) | 1.4 | 46 |

Eight at once under `MemoryMax=64M` took the same. Today's method answers none of the common words across every project at N4 within 2 s ([S7](spikes/s7.md#time)).

### Commands

```sh
# a scratch copy and SurrealDB on 22201 (never 7070 or 8000), N4's text out, then the copy deleted
cp -a ~/scratch/m195/n4 ~/scratch/m220/n4
# SurrealDB 4.0.1 in a transient user unit at Nice=10, as docs/spikes/s7/svc.sh starts it, on 127.0.0.1:22201
python3 docs/spikes/s7/export.py n4 22201 n4-text.jsonl     # 11 s, 1,180,382 lines
cargo build --release -p muster-search --example measure
measure build idx n4-text.jsonl
measure query idx --reps 5 "relay outage" ...; measure query idx --reps 5 --project lt01 ...
measure query idx --reps 3 --threads 8 ...                   # and again under MemoryMax=64M
measure write idx-w --n 200                                  # on a copy of idx
measure notes idx-n --mib 1|4|8|16 --kind words|distinct|mixed   # each on a fresh copy of idx
```

```text
{"op":"build","tasks":579875,"notes":600507,"notes_cut":0,"s_total":17.31,"bytes":27072498,"memory":{"VmHWM_kib":68324,...}}
{"op":"write","n":200,"writes_per_s":69.0,"commit_ms_p50":13.06,"commit_ms_p95":20.65,"commit_ms_max":23.37,...}
all  lease claim     t=1 hits= 20 first=11.21 med=10.99 max=11.21 rss=20228 anon=3768
all  lease claim     t=8 hits= 20 first=20.25 med=20.01 max=20.36 rss=22036 anon=5284
```
