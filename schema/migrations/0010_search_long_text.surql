-- Text over 1 MiB for full-text search (GitHub #429; docs/data-model.md, "Stopwords"). 0009's
-- fn::search_words ran two regex `string::replace` over the whole text, and SurrealDB 4.0.1
-- refuses a `string::replace` whose output is over 1 MiB (its generation limit,
-- `Output must not exceed 1048576 bytes`), so a title, body or note over 1 MiB failed to be
-- written at all. The requests themselves may be 4 MiB.
--
-- This redefines the function so that no step of it makes a string over 1 MiB with a function
-- that has the limit. In 4.0.1's source the limit is on `string::replace`, `concat`, `join`
-- and `repeat`; `string::len`, `slice`, `starts_with`, `ends_with`, `bytes::len` with
-- `<bytes>`, `array::map` and `array::join` have none, and `array::range` has one only on
-- the size of the array it makes (a few elements here).
--
-- - Up to 1 MiB, the text goes through 0009's two replaces, unchanged.
-- - Over it, the punctuation goes in pieces of 131,072 characters (at most 512 KiB), and a run
--   of it that a cut splits, whose two halves would be two spaces, is made one, so the pieces
--   joined are what one replace over the whole would make. A replace's output is never
--   longer than its input, since one space stands for one character or more.
-- - If that text is at most 1 MiB, the stopwords go in one replace over it, as in 0009: so
--   every text 0009 could index comes out the same, byte for byte, and the indexes built
--   with 0009 need no rebuild.
-- - Otherwise each piece is cut at its first space, and the stopwords go from each stretch
--   from one such cut to the next, at most two pieces long (1 MiB). A stopword is a whole
--   word, which a space ends, so a stretch reads as the whole text would, unless a piece has
--   no space at all: a run of 131,072 letters and digits with no space or punctuation in it,
--   where a cut inside it could make a stopword of its first or last few characters.
--
-- One request: it defines a function, which builds nothing.
DEFINE FUNCTION OVERWRITE fn::search_words($text: string) -> string {
    IF bytes::len(<bytes>$text) <= 1048576 {
        RETURN string::replace(
            string::replace($text, /[^\p{Alphabetic}\p{N}]+/, ' '),
            /(?i)\b(?:a|an|and|are|as|at|be|but|by|for|if|in|into|is|it|no|not|of|on|or|such|that|the|their|then|there|these|they|this|to|was|will|with)\b/,
            ' '
        );
    };
    LET $cleaned = array::map(array::range(0, (string::len($text) + 131071) / 131072), |$i|
        string::replace(
            string::slice($text, $i * 131072, ($i + 1) * 131072),
            /[^\p{Alphabetic}\p{N}]+/,
            ' '
        )
    );
    LET $pieces = array::map(array::range(0, array::len($cleaned)), |$i|
        IF $i > 0 AND string::ends_with($cleaned[$i - 1], ' ') AND string::starts_with($cleaned[$i], ' ') {
            string::slice($cleaned[$i], 1)
        } ELSE {
            $cleaned[$i]
        }
    );
    LET $spaced = array::join($pieces, '');
    IF bytes::len(<bytes>$spaced) <= 1048576 {
        RETURN string::replace(
            $spaced,
            /(?i)\b(?:a|an|and|are|as|at|be|but|by|for|if|in|into|is|it|no|not|of|on|or|such|that|the|their|then|there|these|they|this|to|was|will|with)\b/,
            ' '
        );
    };
    LET $cuts = array::map($pieces, |$piece| {
        LET $head = string::replace($piece, /[ ][\s\S]*/, '');
        RETURN [$head, string::slice($piece, string::len($head))];
    });
    RETURN array::join(
        array::map(array::range(0, array::len($cuts)), |$i|
            string::replace(
                string::concat(IF $i == 0 { $cuts[0][0] } ELSE { '' }, $cuts[$i][1], $cuts[$i + 1][0] ?? ''),
                /(?i)\b(?:a|an|and|are|as|at|be|but|by|for|if|in|into|is|it|no|not|of|on|or|such|that|the|their|then|there|these|they|this|to|was|will|with)\b/,
                ' '
            )
        ),
        ''
    );
};
