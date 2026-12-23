-- A cap on the text full-text search indexes (GitHub #659; docs/search-index.md, "The cap on
-- text"). Indexing is part of the write, inside a store call's 2 seconds, and a replaced body
-- is read twice: a 4 MiB body of base64 or of words all different took 10 to 24 s to replace,
-- so the write failed as unavailable (exit 6) and a retry didn't help. Decided by the user on
-- 2026-12-22: index less.
--
-- fn::search_words now reads the first 65,536 characters of a text, muster_core's
-- INDEXED_CHARS (a test keeps the two equal): string::slice counts characters, so the cut is
-- never inside one. That is at most 256 KiB, under the 1 MiB that 4.0.1 lets a
-- string::replace make, so 0010's cutting into pieces goes, and the two replaces are 0009's.
-- Titles are far shorter than the cap. The whole text is still stored.
--
-- A row written before this holds terms from all of its text, so task_body and note_text are
-- removed and defined again, as 0009 did, one request each: old and new rows agree. (An update
-- alone would leave no stale term, since 4.0.1 removes the terms it recorded for the row, not
-- what the function makes of the old text now.) musterd is stopped while a migration runs. A
-- second run of the file builds them again, which changes nothing but takes as long.
DEFINE FUNCTION OVERWRITE fn::search_words($text: string) -> string {
    RETURN string::replace(
        string::replace(string::slice($text, 0, 65536), /[^\p{Alphabetic}\p{N}]+/, ' '),
        /(?i)\b(?:a|an|and|are|as|at|be|but|by|for|if|in|into|is|it|no|not|of|on|or|such|that|the|their|then|there|these|they|this|to|was|will|with)\b/,
        ' '
    );
};
REMOVE INDEX IF EXISTS task_body ON task;
DEFINE INDEX OVERWRITE task_body ON task FIELDS body FULLTEXT ANALYZER words BM25 CONCURRENTLY;
-- muster: next request
REMOVE INDEX IF EXISTS note_text ON note;
DEFINE INDEX OVERWRITE note_text ON note FIELDS body FULLTEXT ANALYZER words BM25 CONCURRENTLY;
