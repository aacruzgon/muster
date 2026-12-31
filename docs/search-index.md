# The search index

`muster search` and `/v1/search` answer from a full-text index that `musterd` keeps itself, with [tantivy](https://github.com/quickwit-oss/tantivy), instead of SurrealDB's full-text indexes ([GitHub #455](https://github.com/aacruzgon/muster/issues/455), Muster task `muster-220`). [The S7 spike](spikes/s7.md) measured why: at N4 no search across every project for a common word answered within SurrealDB's 2 seconds, and those searches filled SurrealDB's memory; a tantivy index answered every one in milliseconds and found the same tasks. The user adopted it on 2026-12-14 with these decisions:

1. A tantivy index inside `musterd` replaces SurrealDB's full-text search, keeping today's results: the same tasks match, the analyzer makes the terms `fn::search_words` and the `words` analyzer make ([Stopwords](data-model.md#stopwords)), and the 500 cap, the 4 MiB text budget ([#432](https://github.com/aacruzgon/muster/issues/432)) and the timeout message ([#418](https://github.com/aacruzgon/muster/issues/418)) stay.
2. `musterd`'s write path hands each committed write to the indexer, so a search right after a write sees it. After a crash between the database's commit and the index's, and at every start, the index catches up from the change feed by [ADR 0004](decisions/0004-notifications-from-the-change-feed.md)'s overlap rule, or is built again; a restore removes it, as it removes the notifier's cursor; an import builds it again.
3. A task's notes are one field, with a cap on the note text indexed per task.
4. While the index builds, a search answers 503 with a message that says so.
5. The memory split (`1536M` for SurrealDB, `368M` for `musterd`) stays until Phase 4 measures SurrealDB without search; whether SurrealDB's own full-text indexes (0009, 0010) go is a later decision.

It landed in three pull requests: the index itself (`crates/muster-search`, [#456](https://github.com/aacruzgon/muster/pull/456)); `musterd`'s keeper of it, fed by its write path and the change feed, and its recovery ([#478](https://github.com/aacruzgon/muster/pull/478)); and the route switch, measured through `musterd` at N4 ([#504](https://github.com/aacruzgon/muster/pull/504)).

## The index

`muster-search` is a library crate that depends on `muster-core` only ([Repository layout](repository.md)). The index holds one document per task:

| Field | What | Indexed as |
| --- | --- | --- |
| `id` | The task's id, `lt01-57` | One term, to replace or remove the task's document |
| `project` | Its project's key | One term, to search one project; a fast field, to order ties |
| `number` | Its number | A fast field, to order ties |
| `title`, `body` | Its title and body, the body up to the cap ([The cap on text](#the-cap-on-text)) | The analyzer's terms, with their frequencies |
| `notes` | Its notes, newest first, a line each, up to the caps ([Notes](#notes)) | The same |

Nothing is stored but the terms, their frequencies and the two fast fields: no positions, no copy of the text. A search names its hits by the fast fields, and `musterd` reads the tasks themselves from SurrealDB, as it does today.

### The analyzer

The index's terms are SurrealDB's, made the same way, step by step (`muster_search::terms`):

1. **`fn::search_words`**: of the text's first 65,536 characters ([The cap on text](#the-cap-on-text)), each run of characters that are neither letters nor digits becomes a space, then each stopword that stands as a whole word, in any case, becomes a space. These are the migration's two regexes, run by the `regex` crate, the engine SurrealDB 4.0.1 runs them with, so even its case folding (`ſuch` is the stopword `such`) and its word boundaries (a stopword next to `²` stands alone) are the same.
2. **The `blank` and `class` tokenizers**: the text is split at spaces, and each piece again where letters give way to digits or digits to letters. Since the stopwords went first, `the1` keeps `the` (its terms are `the` and `1`), `p0` is `p` and `0`, and `IPv6` is `ipv` and `6`: the differences the audit of #448 found in S7's prototype, which split first.
3. **`lowercase` and `snowball(english)`**: `to_lowercase`, then the English stemmer of `rust-stemmers` 1.2.0, the crate and version SurrealDB's filter calls.

The one difference is deliberate: tantivy drops a term over 65,530 bytes, which SurrealDB keeps, so the index cuts such a term to its first 65,530 bytes, at a character boundary, in the text and in a search alike. A search for a word that long then also finds a word with the same first 64 KiB.

Tests check this against SurrealDB itself (`crates/muster-store/tests/analyzer_terms.rs`): the index's terms equal `search::analyze('words', ...)`'s, in order, for the 44 inputs of the audits of 0009 and 0010, 14 cases of letters next to digits, every stopword alone and next to digits, 300 random texts, texts of 1 KB to 4 MiB and text on either side of the cap. The analyzer has a version, `muster_search::FORMAT`: an index of another format is built again, so a change to the stopwords or the analyzer reaches every document.

### The cap on text

Search indexes a task's body and each of its notes **up to its first 65,536 characters** (`muster_core::INDEXED_CHARS`; decided by the user on 2026-12-22, "index less", [GitHub #659](https://github.com/aacruzgon/muster/issues/659)). The whole text is still stored and shown; a search doesn't find a word past there. A character is a Unicode scalar value, as SurrealDB's `string::slice` counts, so the cut is never inside one; it is 64 KiB of ASCII and at most 256 KiB of any text. A word the cut splits is indexed as far as the cut. A title is at most 200 characters, so it is indexed whole.

Why a cap: SurrealDB's full-text indexes are still kept ([Data model](data-model.md#stopwords)), and indexing is part of the write, inside a store call's 2 seconds ([Concurrency](concurrency.md#retries-and-timeouts)). Replacing a body analyzes both the old and the new. With all of the text indexed, a 3 MiB body of base64 couldn't be replaced even on an idle Mac, and a retry didn't help (the audit of [#645](https://github.com/aacruzgon/muster/pull/645)).

The one rule is applied in two places, which tests hold together: `fn::search_words` (migration `0014_search_index_cap`, so SurrealDB's indexes) and `TaskText`, which the store fills for this index with only the capped text read from the database. Migration 0014 builds `task_body` and `note_text` again, and this index's format changed with it, so text written before is indexed as text written since.

**Measured** on 2026-12-23 on the PC, SurrealDB 4.0.1 alone in a transient user unit, at load 18 to 31 from CI and another worker's build. Each write is one transaction like the store's: a 4 MiB record with a full-text index, and an event and its mirror that hold the old and new text. Whole text indexed, on `surrealkv:` with `sync=every`, seconds:

| 4 MiB of | Create | Replace | Note |
| --- | --- | --- | --- |
| prose | 0.90 | 0.94 | 0.87 |
| base64 | 4.3 | 9.8 (max 10.0) | 5.0 |
| words all different | 8.8 | 24 (max 36) | 9.6 (max 23) |

A replace of the same 4 MiB on the memory engine, the caps taken in turn so that the load fell on each alike, median and max of 6, seconds:

| Characters indexed | Words all different | 4-byte letters | 3-byte letters | base64 |
| --- | --- | --- | --- | --- |
| 1 (storing it alone) | 0.33 / 0.47 | 0.31 / 0.42 | 0.29 / 0.31 | 0.28 / 0.35 |
| 32,768 | 0.36 / 0.85 | 0.42 / 0.45 | 0.37 / 0.41 | 0.33 / 0.45 |
| **65,536** | 0.35 / 0.44 | 0.46 / 0.53 | 0.49 / 0.57 | 0.36 / 0.53 |
| 131,072 | 0.51 / 0.55 | 0.68 / 1.30 | 0.69 / 0.79 | 0.40 / 2.42 |

So the cap adds about 0.2 s at most to storing the text. The same runs on `surrealkv:` had stalls of up to 7.5 s at every cap from 32,768, the chosen one included, which the back-to-back 4 MiB writes themselves caused: they are the disk's, not the analyzer's, and say nothing about which cap is safe.

The [audit of #764](https://github.com/aacruzgon/muster/pull/764#issuecomment-7997323417) measured the same replace again on the PC, at load 15 to 27, median and max, seconds:

| Characters indexed | Memory: words all different | Memory: base64 | Memory: 4-byte letters | `surrealkv:` words all different | `surrealkv:` 4-byte letters |
| --- | --- | --- | --- | --- | --- |
| **65,536** | 0.22 / 0.33 | 0.19 / 0.22 | 0.24 / 0.29 | 0.14 / 0.16 | 0.18 / 0.22 |
| 131,072 | 0.29 / 0.40 | 0.26 / 0.64 | 0.34 / 0.53 | 0.20 / 0.22 | 0.28 / 0.38 |

At 131,072 no run of the audit's on `surrealkv:` passed 0.57 s, the highest in a run not in the table. So **65,536 is a round number with a wide margin under the 2 s, not the most that fits**: the user chose it over a larger one (2026-12-23).

### A search

A search reads its words as the store does ([Search](data-model.md#search)): the text split at whitespace, each word's punctuation made spaces, each word's terms by the analyzer; a word with no term (punctuation or stopwords only) is dropped, and a word whose terms an earlier one had (`Relays` after `relay`) counts once. A task matches when **every word** is in some field, a word's terms all in one field (`p0-2` matches only where `p`, `0` and `2` are in one field), as today.

Its score is the sum, over the words, of the BM25 score of each field the word matched in, and hits are ranked by score, the highest first, then by task id, as the store ranks them. tantivy's own top-k collector breaks a tie by where the documents lie in the index, so the index has a collector of its own: each segment keeps its best by score, then by the project key's ordinal in that segment's dictionary (which sorts as the keys do) and the number, and the segments' best are then sorted by score, key and number together. Ties are common in text as uniform as the load seed's.

The scores differ from SurrealDB's in three ways S7 recorded: a task's notes are one field, where SurrealDB scored its best single note; tantivy keeps a field's length in one byte, so BM25's length term is rounded; and it adds in `f32`. A fourth is tantivy's: until it merges segments, a replaced or removed document still counts in BM25's statistics (the number of documents, how many hold a term, their average length), where SurrealDB's indexes drop it at once, so writes to one task move the scores of others a little (`a_replaced_document_counts_in_the_scores_until_a_merge`). So the order of hits that score close together can differ from today's.

Each hit says where any of its words matched (`title`, `body`, `notes`), from a second pass over the hits only.

A test builds the index from the store's export of random corpora in two projects, of words where the analyzers could differ, and checks that every query, in every project and in each one, finds the tasks the store's search finds, matched in the same fields (`crates/muster-store/tests/search.rs`, `the_index_finds_what_the_store_finds`).

### Notes

A task's notes are one field (decision 3), so a document is replaced whole, and every write to a task reads its notes again. Of each note it reads the first 65,536 characters ([The cap on text](#the-cap-on-text)). Notes are unbounded in number, so the index holds at most **1 MiB** of a task's notes (`muster_core::NOTES_BYTES`): **the newest** (decided by the user on 2026-12-14), the note that crosses the cap keeping its end, cut where a word starts, and the older ones left out. So a note just added is always searchable, and a search doesn't find a word that is only in a task's notes older than its newest MiB. `muster_core::TaskText` holds the rule, once: the store reads a task's notes newest first into it, and the index indexes what it kept.

Notes as one field also change what matches in one case: a word the analyzer splits (`p0-2`, whose terms are `p`, `0` and `2`) matches a task whose notes hold its terms in two notes (`p0` in one, `2` in a later one), which SurrealDB, holding each note apart, doesn't match (`crates/muster-store/tests/search.rs`, `a_word_split_over_two_notes_matches_in_the_index_only`). A word of one term, and every word in a title or a body, match as they do today.

Why 1 MiB: indexing one document takes memory in proportion to its text, measured on the PC by indexing one task into N4's index in a process of its own (`measure notes`, below). The peak of the process (`VmHWM`), which held about 8 to 23 MiB before:

| Text | 1 MiB | 4 MiB | 8 MiB | 16 MiB |
| --- | --- | --- | --- | --- |
| Words from a vocabulary of 50,000 (prose) | 21 MiB | 32 MiB | 48 MiB | 79 MiB |
| A new word each time (the most terms) | 33 MiB | 90 MiB | 165 MiB | 303 MiB |
| A letter and a digit by turns (the most tokens) | 19 MiB | 31 MiB | 47 MiB | 79 MiB |

So prose costs about 4 MiB of memory a MiB of text, and text whose every word is new about 18 to 19 MiB a MiB, most of it tantivy's table of the document's terms. A task's body was indexed whole then, up to 4 MiB, so the largest document was 4 MiB of body and 1 MiB of notes: at most about 100 MiB at the peak. Since the cap on text, a body is at most 256 KiB, so the largest document is about 1.25 MiB of text and at most about 25 MiB at the peak, which `musterd` gets back after the commit, against about 165 MiB with a cap of 4 MiB. The user took the cap of 1 MiB with the newest notes kept (2026-12-14).

An analyzer that made every token at once instead of one at a time took 140 MiB for 4 MiB of letters and digits by turns, two million tokens, before tantivy indexed any of it; the analyzer hands tantivy one term at a time.

### On disk

The index lives in a directory of its own, which holds one generation of it at a time, in a subdirectory named by the file `CURRENT` (`g1`, `g2`, ...). A build writes the next generation beside the current one, commits it, and then writes `CURRENT` again (a new file, synced, renamed over the old, and the directory synced), and removes the old generation. A build that stops part way, by a crash or an error, leaves the old index in place and serving; the next build removes what it left. tantivy's own lock refuses a second writer of the same generation, so a second `musterd` on the same directory fails to open it.

Each commit records the index's format and where in the change feed the index is (the position, the caller's text) in tantivy's commit payload. An index with no `CURRENT`, one whose generation is missing or damaged, or one of another format opens as one to build (`Opened::Build`); a commit's files that can't be read are a damaged index, which a build replaces.

At N4 the index is 27 MB, and a build needs twice that while the old generation is still there.

## Reading the text

The store reads a task's text for the index (`Store::task_texts` and `Store::index_texts`): its title, its body and its newest notes up to the cap. On SurrealDB each read takes the notes' places and lengths first (`string::len`, through the `note_task` index), picks each task's newest notes until their lengths reach the cap, and only then reads those notes' bodies, so `musterd` never holds more of a task's notes than the cap and the one note that crosses it. It reads them in parts, each a reply of about half the SDK's 64 MiB limit (at most one note past the half): the lengths are characters, and the kept notes of the keeper's 16 tasks can pass 64 MiB of four-byte text, which in one reply reset the connection at every try and left searches busy (GitHub #588). Lengths are characters, which a text's bytes are never fewer than, so reading until the characters reach the cap reads at least the cap's bytes. `index_texts` reads one project's tasks after a number, a page at a time (at most 200, and as many as fit in a byte budget, chosen from the lengths before any text is read), each task once and in number order, from the project's record range as `list` reads it; a build adds each page's tasks as they come, and tantivy's builder doesn't check for a task added twice, so the read is what keeps each task to one document. Of a body and of each note they read only the first 65,536 characters (`string::slice`). Both reads have a default in the `Store` trait, over `task`, `notes` and `tasks`, which `MemStore` uses, and a test checks SurrealDB's against it (`crates/muster-store/tests/index_texts.rs`).

## The keeper

`musterd`'s keeper of the index (`crates/musterd/src/search_index.rs`) runs beside the notifier, on the directory `search_index` names in `musterd.toml`, by default `~/.local/state/musterd/search`, under the state directory the hardened unit already lets it write (`StateDirectory=musterd`, [Operations](operations.md#services-on-the-pc)). With no home directory and no `search_index` it keeps no index.

- **Two ways in.** A route that writes a task's text, or may add a note to it (create, edit, a note, and release, close, block and reopen), hands the task to the keeper once the database has committed the write; a write the store refused hands nothing over. A search asks the keeper for the index (`Indexer::fresh`), and the keeper first reads again every task handed over before the search asked, replaces their documents and commits (about 13 ms at N4, [below](#measured)), so a search right after a write sees it. The change feed is the other way in: every second the keeper reads it through the follower the notifier and `/v1/stream` share (`crates/musterd/src/feed.rs`), by [ADR 0004](decisions/0004-notifications-from-the-change-feed.md)'s overlap rule, and reads again each task a `created`, `edited` or `note_added` event names.
- **One position, from the feed only.** Each commit records where in the change feed the index is: the newest stamp the follower delivered, plus one, as the notifier's cursor is. Only the feed moves it. A commit made for a route's write keeps the position the feed last gave: SurrealDB doesn't tell a writer its commit's versionstamp, and a position taken from anything else (the clock at the write, say) could pass a commit that became visible later, so a crash between a database commit and the index's would leave a write that recovery never reads again (the audit of #456). A read of the feed that fails, or a commit of what it brought, puts the follower back at the recorded position, so the next poll reads it all again; an idle server records its position at most once a minute, since a commit costs an fsync.
- **Recovery.** At every start the keeper opens the index and follows the feed from the overlap (5 s) before its recorded position, so every commit since, and any that became visible late, is read again; reading a task twice changes nothing. So a crash between the database's commit and the index's, a write the routes never handed over (an admin command, a migration), and writes while `musterd` was down are all read from the feed. An index it opens serves no search until that read has reached the feed's end (searches meanwhile answer that the index is building), so a write the last `musterd` acknowledged and stopped before indexing is in the first search's answer. A read of a task's text that fails during that catch-up leaves the task pending, as it does once the index serves (Busy, never stale, below): the index opens, and its first search reads the task again or is answered busy. A read of the feed that fails, or of where it starts (The database's identity, below), is tried again a second later, and after three failures in a row the keeper builds the index instead: a build needs nothing from the feed before it began, so a feed that can't be read, such as one holding a change set past the SDK's 64 MiB reply limit, doesn't keep search down. After that the feed is read every second.
- **When it builds.** With no index, one of another format, a damaged one, one with no position, one whose position is older than the change feed keeps (29 of its 30 days), or one of another database (below), the keeper builds a new one beside it from each project's pages of text, taking its position from the clock before the first page is read, as the notifier does with no cursor, and then follows the feed from the overlap before it, which brings every write made during the build. Meanwhile a search is told the index is building (503, [below](#the-search-route)), and a failed open or build is tried again after 5 seconds. The tasks routes hand over meanwhile are kept, and read again into the new index before it answers its first search: the build may have read a task's project before its write, and the feed brings it only a poll later (the audit of #504).
- **The database's identity.** An index belongs to the database whose change feed holds every commit since the overlap before its position. A database restored from an export holds the records, but `surreal import` writes no change of the records it loads, only each table's definition, stamped when it ran (tried on 4.0.1: a table of two records, exported and imported into a new server, whose feed then held the definition alone). So the restored database's feed starts at the restore, after the position of any index kept from before it. At each start the keeper reads where the feed starts (`Store::feed_start`: the first change of `task`'s feed, its definition included), and builds the index again when that is after the overlap before the index's position. A restore that skipped removing the index ([Backup and recovery](backup-and-recovery.md#restore), step 7) therefore can't serve tasks the restored database doesn't have, nor miss the edits it lost. A record in the database naming the index couldn't tell the two apart: the export carries it, and the restore brings it back. A database younger than the overlap, a new install's, also builds again at a start, which costs little.
- **Imports.** An import writes its tasks' and notes' history in one commit, each entry marked `imported`, and in the same commit one small marker of the compact background feed naming its new projects (GitHub #497). The keeper and the notifier read that compact feed: normal events keep their ids, order and commit stamps, and an import is its marker alone, so neither reads the import's history or task records, on its first read or on the idle overlap reads after it. The import route asks the keeper for a build once its import commits (`Indexer::rebuild`), and a keeper that meets an import's marker in the feed stamped after its index's build began builds again by itself, so a crash between the import's commit and the route's ask loses nothing. An imported commit stamped before the build began is one the build read, or one that committed during it, whose route's ask then has the build made again; a keeper that opens an index after a restart also builds again for an imported commit within the overlap before the build began. While it builds, searches answer 503, as at a first start. A cursor from before migration 0011 first catches up through a compact migrated prefix, with the original commit stamps and old imports reduced to project markers.
- **Busy, never stale.** A search sees every write `musterd` acknowledged before it, or is answered that it can't. The tasks handed over belong to the keeper, not to one index: a build, a failed open or build and its 5 s wait, and an index built again for an import all keep them, and the next index reads them again before it answers a search. A write acknowledged by a `musterd` that then stopped is read from the feed before the next one's index serves (Recovery, above). When a task's text can't be read again (SurrealDB past its 2 s, say), the searches waiting for it are answered busy (503, exit 5); the task stays handed over and the index serves on, and the next search or read of the feed reads it again. Only a failure of the index itself (an open, a write or a commit of its files) or of a build stops it, for 503s until it is opened again 5 s later: a failed read of the feed or of a task's text, at a start or while it serves, doesn't. What isn't covered: a write by something other than `musterd`'s routes (an admin command, a migration) is in the index only once the feed brings it, within a second, and only if it writes a `created`, `edited` or `note_added` event, since those are what the keeper reads tasks again for. An admin command or migration that rewrites a task's title, body or notes without one of those events must remove the index (`~/.local/state/musterd/search`) with `musterd` stopped, as a restore does ([Backup and recovery](backup-and-recovery.md#restore), step 7), so the next start builds it again; none does today.
- **The first start after #504.** #478's index recorded its position as a plain number, and #504's records it with when its build began (`Mark`). The first start of a `musterd` with #504 finds no position it can read, and builds the index again, once: at N4 about 60 s, during which searches answer 503 (exit 6), "the search index is building". Later starts open it.
- **Restore.** A restore still removes the index directory, as it removes the notifier's cursor ([Backup and recovery](backup-and-recovery.md#restore), step 7), and the next start builds it again; the identity check is what holds if the step is skipped.

## The search route

`GET /v1/search` asks the keeper for the index (`Indexer::fresh`), searches it on a blocking thread, then reads the hits' tasks from the store as before: the hits that fit in 4 MiB of task text, 8 tasks at a time, all within the store's 2 seconds from the search's start, with the same timeout message ([CLI and API](cli-and-api.md#search)).

- **A turn.** A search takes one of the four turns task lists and histories share (wait up to 1 s, then busy, 503, exit 5): what it holds is its hits' tasks, up to 4 MiB, as a page of tasks does. The one-at-a-time cap on searches across every project was for SurrealDB's search, which held every project's hits; the index's search holds its top hits only.
- **Fresh, within a bound.** A search waits at most 1 s, half the store's 2 s, for the keeper to take in the writes handed over before it. Past that, or when a task's text couldn't be read again in that time, it is answered busy, "the search index is still taking in recent writes: try again" (503, exit 5), never with an answer that leaves them out. At N4 the wait is milliseconds. Before the cap on text, indexing the largest document a task could make (a 3.9 MB body of words all new, and 1 MiB of notes) took 2 to 8 s on the loaded PC, and searches in that time were answered busy; the largest document is now about a quarter of that.
- **While it builds**, a search is answered 503 (exit 6), "the search index is building: try again in a minute"; a keeper that failed and is trying again is 503 too, with its reason.
- **An unknown project is 404**, as before: the route reads the project first, since the index can't tell a project with no match from one that doesn't exist.
- **A hit the database no longer holds is left out.** Tasks aren't deleted, so the index names one only between a restore and its rebuild.
- **Bounded text.** Search text of more than 64 words, cut as the analyzer cuts terms (`IPv6` is two), or of more than 4,096 bytes is refused (exit 1, `muster_core::SearchText`), by the CLI before it asks and by the route: each word is a term looked up and scored in every task that has it, and a query of 15,176 words (60 KB) took tantivy to 473 MiB in the audit of #456.
- **With no index kept** (no `search_index`, so no home directory), the store's own full-text search answers, as before the index, one search across every project at a time.

### Similar titles

A create's lookup of similar tasks, and `GET /v1/search?similar=true`, ask the index two things of their own ([Duplicate tasks](duplicate-tasks.md#how-it-is-computed)):

- **The candidates** (`SearchIndex::title_candidates`): the tasks of one project whose titles have *any* of the title's terms, the best 50 by the summed weight of the terms they share, then by task id. A term's weight is BM25's inverse document frequency among every project's titles, without BM25's factors for repeats and length.
- **The weights** (`SearchIndex::weigh`): the terms of the new title and of the candidates' titles, as the store has them now, each with its weight, all from one state of the index. `muster_core::similar_titles` then applies the rule.

The index's format doesn't change: the `title` field already holds what both need. A replaced document counts in the weights until a merge, as it does in a search's scores.

A create waits for the index as a search does, but takes no turn and has 250 ms for the whole lookup (`search_index::LOOKUP`); past that, or with the index building, busy or absent, the task is created without it.

**Measured** on 2026-12-30 at N4's scale, 50 projects of 10,000 tasks, titles of 4 to 13 words and no bodies, on a GitHub-hosted Linux runner with 4 CPUs and nothing else running: SurrealDB 4.0.1 on `surrealkv:`, and `musterd`'s routes called in process, with its own crates and the main libraries optimized. 300 creates of each kind, taken in turn, and 400 for each of the two with 8 agents:

| A create, in milliseconds | p50 | p95 | p99 | max |
| --- | --- | --- | --- | --- |
| Without the lookup | 15.5 | 22.0 | 23.8 | 27.0 |
| With it, the index up to date | 23.4 | 33.1 | 147.7 | 180.6 |
| With it, another write just before | 47.3 | 151.4 | 168.6 | 178.4 |
| 8 agents at once, without it | 54.5 | 72.9 | 81.5 | 91.4 |
| 8 agents at once, with it | 132.2 | 220.5 | 244.4 | 310.5 |

**Skipped:** 1 lookup of 1,300, as too slow, while 8 agents created at once; none of the 900 before that.

The parts of a lookup with the index up to date, p50 and p95: the candidates 2.7 and 3.9 ms, the store's read of up to 50 tasks 2.3 and 44 ms, the weights 2.2 and 3.6 ms. So, right after another write, **most of what a lookup adds is the wait for the index to take that write in**, which is more than the 13 ms a commit took on the PC ([below](#measured)): the keeper also reads each task again, takes the asks one at a time, and reads the change feed every second. A create with nothing written just before it adds about 8 ms at the median. The test that measured this isn't kept: it is in the history of the pull request that built the lookup ([#1207](https://github.com/aacruzgon/muster/pull/1207)).

The index's part alone, by `measure titles` and `measure similar` (`crates/muster-search/examples/measure.rs`), a release build on a Mac, 500,000 titles: at most 1.2 ms for the candidates and 0.5 ms for the weights of 51 titles, over four titles, 5 times each.

The keeper's state isn't in `muster doctor` or the metrics yet: a check of its own would change the doctor's contract (`muster-api`, `openapi.yaml`, the UI's fixtures), so it is left to a pull request of its own. Its log says when it opens, builds and fails.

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

These are the commands of the measurement, in short: `...` stands for the rest of the queries.

```sh
# a scratch copy and SurrealDB on 22201, never 7070 or 8000, the text of N4 out, then the copy deleted
cp -a ~/scratch/m195/n4 ~/scratch/m220/n4
# SurrealDB 4.0.1 in a transient user unit at Nice=10, as docs/spikes/s7/svc.sh starts it, on 127.0.0.1:22201
# 11 s, 1,180,382 lines
python3 docs/spikes/s7/export.py n4 22201 n4-text.jsonl
cargo build --release -p muster-search --example measure
measure build idx n4-text.jsonl
measure query idx --reps 5 "relay outage" ...; measure query idx --reps 5 --project lt01 ...
# and again under MemoryMax=64M
measure query idx --reps 3 --threads 8 ...
# on a copy of idx
measure write idx-w --n 200
# each on a fresh copy of idx, and with 4, 8 and 16 MiB, and the kinds distinct and mixed
measure notes idx-n --mib 1 --kind words
```

```text
{"op":"build","tasks":579875,"notes":600507,"notes_cut":0,"s_total":17.31,"bytes":27072498,"memory":{"VmHWM_kib":68324,...}}
{"op":"write","n":200,"writes_per_s":69.0,"commit_ms_p50":13.06,"commit_ms_p95":20.65,"commit_ms_max":23.37,...}
all  lease claim     t=1 hits= 20 first=11.21 med=10.99 max=11.21 rss=20228 anon=3768
all  lease claim     t=8 hits= 20 first=20.25 med=20.01 max=20.36 rss=22036 anon=5284
```

## Measured through `musterd`

On 2026-12-14 on the PC (#504), through `/v1/search` end to end, HTTP and the reads of the hits' tasks included: a scratch copy of `~/scratch/m195/n4` migrated to schema 10, SurrealDB 4.0.1 under `MemoryMax=1536M` and a release `musterd` under `MemoryMax=368M`, each a transient user unit at `Nice=10` on ports 22201 and 22202, the PC at load 9 to 25 from other workers' builds. The copy was deleted afterwards.

| | Result |
| --- | --- |
| First start, the index built | 60 s for 579,875 tasks, `musterd`'s peak 83 MiB, 26 MB on disk (the audit of #478: 75 s, 84 MiB) |
| A write, then at once a search for its new word, in `lt01` or every project | 750 of 750 found in five runs (create, note and edit, 250 each), the search after p50 26 to 35 ms, p95 104 to 122 ms. Under 8 searches at once with `limit=500`, 19 of 180 such searches were busy (all four turns taken) and none was stale. The first run, before the script printed what it missed, didn't find 2 of 30 creates; its search times (max 1.03 s) fit busy answers |
| A search of 65 words, or of 4,097 bytes | Refused, exit 1 |

Searches, the median of 5 alone and of 8 at once (3 rounds), in milliseconds, `limit=20`:

| Query | Every project, alone | 8 at once | `lt01`, alone | 8 at once |
| --- | --- | --- | --- | --- |
| `relay outage` | 13.7 | 66.4 (max 106) | 27.7 | 103 (max 199) |
| `relay in the outage` | 13.3 | 48.1 (max 72) | 15.3 | 109 (max 187) |
| `watchdog` | 12.4 | 60.5 (max 81) | 25.9 | 70.1 (max 125) |
| `outage radio` | 27.1 | 103 (max 135) | 21.4 | 86.9 (max 148) |
| `radio` | 28.5 | 81.1 (max 159) | 18.6 | 70.1 (max 125) |
| `radio anchor` | 29.8 | 80.6 (max 161) | 16.2 | 74.6 (max 114) |
| `lease claim` | 28.1 | 75.5 (max 114) | 13.3 | 81.7 (max 171) |
| `zebra` | 1.7 | 3.8 (max 6) | 4.1 | 12.5 (max 60) |
| `radio anchor lease claim parser buffer` | 59.5 | 113 (max 167) | 58.7 | 67.6 (max 118) |

With `limit=500` a search across every project took 214 to 288 ms alone (500 tasks read), and 1.0 s with 8 at once, some of them busy. Before the index, none of the common words across every project answered within 2 s at N4 ([S7](spikes/s7.md#time)).

**Memory with the largest document indexed** (the re-audit of #478, `muster-248`). `PAGES_AT_ONCE` was set from a peak of 302 MiB under `musterd`'s 368M, measured without the keeper. On a fresh scratch database under the same limits (SurrealDB couldn't write a 3.9 MB task into N4's copy within 2 s), with 25 tasks of 1 MiB and 25 notes of 1 MiB on one of them: 32 clients at once, 16 reading every page of `list` and 16 every page of `show --notes` (uncompressed), while a task with a 3.9 MB body of words all new and 1.5 MB of notes had its title edited 6 times, each edit making the keeper read and index its whole text again. `musterd`'s cgroup peak, in MiB, a fresh `musterd` each run, the PC at load 17 to 36:

| | glibc's default arenas | `MALLOC_ARENA_MAX=2` |
| --- | --- | --- |
| The pages alone | 251 to 352 (6 runs) | 153 to 168 |
| The pages, and the largest document indexed 6 times | 363 to 368, 15 MiB swapped once (3 runs) | 203 to 219 |
| The largest document indexed 6 times alone | 270 to 294 | |
| Its 3.9 MB body edited 6 times, with the index off | 99 | |
| The same edits with the index on | 285 | 130 (1 arena: 101) |

The keeper's own work is small: the cost is glibc's arenas. glibc gives each thread that allocates an arena of its own, up to 8 per core (128 on the PC), and keeps what a thread freed in its arena. The keeper works on tokio's blocking threads, so what it freed stayed held beside what the request threads held. So `musterd`'s unit sets `MALLOC_ARENA_MAX=2` (`deploy/systemd/musterd.service`). Searches at N4 took the same under it: medians of 18 to 51 ms alone and 50 to 90 ms with 8 at once. The page load alone also drops below its earlier peak with it.
