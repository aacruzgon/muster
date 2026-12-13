-- Stopwords for full-text search (GitHub #415; docs/data-model.md, "Search"). The `words`
-- analyzer indexed `the`, `in`, `a` and the like, which are in nearly every task and note, so a
-- search for a natural phrase read such a word's whole list of hits and ran out of its 2 s.
--
-- SurrealDB 4.0.1's analyzers have no stopword filter: their filters are ascii, lowercase,
-- uppercase, snowball, ngram, edgengram and mapper, and mapper reads a file on the server's
-- disk. So the analyzer gets a FUNCTION, which 4.0.1 runs on the text before the tokenizers, at
-- index time and at query time alike (`search::analyze` included). fn::search_words makes each
-- run of characters that are neither letters nor digits a space, as the store already does to
-- the words it searches for, then a space of each stopword that stands as a whole word, in any
-- case. The list is muster_core::STOPWORDS, Lucene's English set; a test keeps the two equal.
-- The punctuation goes first so that a stopword next to `_` or a combining mark is dropped as
-- the store drops it, and the index holds no punctuation term, which no search asks for.
--
-- Redefining the analyzer doesn't rebuild the indexes that use it, so each of the three is
-- removed and defined again, which builds it over every row with the new analyzer: one request
-- each, so the runner waits for each build before the next and only one runs at a time.
-- (`REBUILD INDEX` would do the same build, but it is no schema statement, and every request of
-- a migration is one: `musterd`'s own queries refuse them, docs/security.md.) musterd is stopped
-- while a migration runs, so no write waits on a build or finds an index missing. A second run
-- of the file, after one that stopped part way, removes and builds them again, which changes
-- nothing but takes as long.
DEFINE FUNCTION OVERWRITE fn::search_words($text: string) -> string {
    RETURN string::replace(
        string::replace($text, /[^\p{Alphabetic}\p{N}]+/, ' '),
        /(?i)\b(?:a|an|and|are|as|at|be|but|by|for|if|in|into|is|it|no|not|of|on|or|such|that|the|their|then|there|these|they|this|to|was|will|with)\b/,
        ' '
    );
};
DEFINE ANALYZER OVERWRITE words FUNCTION fn::search_words TOKENIZERS blank, class FILTERS lowercase, snowball(english);
REMOVE INDEX IF EXISTS task_title ON task;
DEFINE INDEX OVERWRITE task_title ON task FIELDS title FULLTEXT ANALYZER words BM25 CONCURRENTLY;
-- muster: next request
REMOVE INDEX IF EXISTS task_body ON task;
DEFINE INDEX OVERWRITE task_body ON task FIELDS body FULLTEXT ANALYZER words BM25 CONCURRENTLY;
-- muster: next request
REMOVE INDEX IF EXISTS note_text ON note;
DEFINE INDEX OVERWRITE note_text ON note FIELDS body FULLTEXT ANALYZER words BM25 CONCURRENTLY;
