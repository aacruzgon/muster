//! The `words` analyzer, as SurrealDB runs it since migrations `0009_stopwords` and
//! `0010_search_long_text` (docs/data-model.md, "Stopwords"), so the index holds the terms
//! SurrealDB's full-text indexes hold and a search finds the tasks it found.
//!
//! SurrealDB's analyzer is `FUNCTION fn::search_words TOKENIZERS blank, class FILTERS
//! lowercase, snowball(english)`. Here, in the same order:
//!
//! 1. **`fn::search_words`:** each run of characters that are neither letters nor digits
//!    (`[^\p{Alphabetic}\p{N}]+`) becomes one space, then each stopword that stands as a whole
//!    word (`(?i)\b(?:a|an|...)\b`) becomes a space. These are the migration's two regexes, run
//!    by the `regex` crate, the engine SurrealDB 4.0.1 runs them with, so `ſuch` (a long s,
//!    which `(?i)` folds to `s`) is a stopword here as there, and `the1` keeps `the`, since the
//!    stopwords go before the tokenizers split letters from digits. Over 1 MiB, 0010's
//!    function reads the text in pieces, which reads as these regexes over the whole text but
//!    in one case: a run of 131,072 letters and digits with no space or punctuation, where a
//!    cut could make a stopword of its first or last few characters. That case is read here as
//!    the whole text reads, which is what 0010 meant.
//! 2. **`blank, class`:** the text is split at whitespace, and each piece where the class of
//!    its characters changes between letters and digits (`p0` is `p` and `0`, `IPv6` is `IPv`
//!    and `6`). After step 1 every character is a letter, a digit or a space, so these are the
//!    only splits. A letter is `char::is_alphabetic` and a digit `char::is_numeric`, as in
//!    SurrealDB's tokenizer, where a character that is both is a letter (Roman numerals).
//! 3. **`lowercase`, `snowball(english)`:** `str::to_lowercase`, then the English stemmer of
//!    `rust-stemmers`, the crate and version SurrealDB's filter calls.
//!
//! One difference is deliberate: tantivy drops a term over [`MAX_TERM_BYTES`] (about 64 KiB)
//! where SurrealDB keeps it, so such a term is cut to its first [`MAX_TERM_BYTES`] bytes, at a
//! character boundary, in the text and in a search alike. A search for a word that long then
//! also finds a word with the same first 64 KiB.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use muster_core::SearchText;
use regex::{NoExpand, Regex};
use rust_stemmers::{Algorithm, Stemmer};
use tantivy::tokenizer::{Token, TokenStream, Tokenizer};

/// The longest term the index holds, in bytes: tantivy's own limit (`MAX_TOKEN_LEN`), past
/// which it drops a term.
pub const MAX_TERM_BYTES: usize = u16::MAX as usize - 5;

/// `fn::search_words`'s first regex: a run of characters that are neither letters nor digits.
const PUNCTUATION: &str = r"[^\p{Alphabetic}\p{N}]+";

/// `fn::search_words`'s second regex: a stopword that stands as a whole word, in any case. The
/// list is `muster_core::STOPWORDS`; a test keeps the two, and the migration, equal.
const STOPWORDS: &str = r"(?i)\b(?:a|an|and|are|as|at|be|but|by|for|if|in|into|is|it|no|not|of|on|or|such|that|the|their|then|there|these|they|this|to|was|will|with)\b";

/// The two regexes, compiled once.
static REGEXES: LazyLock<[Regex; 2]> = LazyLock::new(|| {
    [PUNCTUATION, STOPWORDS].map(|pattern| Regex::new(pattern).expect("a valid regex"))
});

/// The English stemmer, which holds no state between words.
static STEMMER: LazyLock<Stemmer> = LazyLock::new(|| Stemmer::create(Algorithm::English));

/// What `fn::search_words` makes of `text`: letters, digits and spaces, with no stopword.
pub fn search_words(text: &str) -> String {
    let [punctuation, stopwords] = &*REGEXES;
    let spaced = punctuation.replace_all(text, NoExpand(" "));
    stopwords.replace_all(&spaced, NoExpand(" ")).into_owned()
}

/// The terms the `words` analyzer makes of `text`, in order, a repeated term each time: what
/// `search::analyze('words', text)` returns, but for terms over [`MAX_TERM_BYTES`].
pub fn terms(text: &str) -> Vec<String> {
    let mut tokens = Tokens::new(text);
    let mut out = Vec::new();
    while let Some(token) = tokens.next_token() {
        out.push(term(token));
    }
    out
}

/// The tokens of a text, one at a time, as the `blank` and `class` tokenizers cut what
/// `fn::search_words` leaves of it: runs of letters or of digits, between spaces. One at a
/// time, since a text of 4 MiB whose letters and digits alternate is two million of them.
#[derive(Debug)]
struct Tokens {
    /// The text as `fn::search_words` leaves it: letters, digits and spaces.
    words: String,
    /// Where the next token's search starts.
    at: usize,
}

impl Tokens {
    fn new(text: &str) -> Self {
        Self {
            words: search_words(text),
            at: 0,
        }
    }

    /// The next token, if any.
    fn next_token(&mut self) -> Option<&str> {
        let rest = &self.words[self.at..];
        let start = self.at + (rest.len() - rest.trim_start_matches(' ').len());
        let mut chars = self.words[start..].char_indices();
        let (_, first) = chars.next()?;
        // Every character left is a letter, a digit or a space: a token ends at a space or
        // where letters give way to digits or digits to letters.
        let letter = first.is_alphabetic();
        let end = chars
            .find(|&(_, c)| c == ' ' || c.is_alphabetic() != letter)
            .map_or(self.words.len(), |(at, _)| start + at);
        self.at = end;
        Some(&self.words[start..end])
    }
}

/// One token's term: lowercased, stemmed, and cut to [`MAX_TERM_BYTES`].
fn term(token: &str) -> String {
    let mut term = STEMMER.stem(&token.to_lowercase()).into_owned();
    if term.len() > MAX_TERM_BYTES {
        let mut end = MAX_TERM_BYTES;
        while !term.is_char_boundary(end) {
            end -= 1;
        }
        term.truncate(end);
    }
    term
}

/// The words a search looks for, as the store reads them (`muster_store`'s `words`): `text`
/// split at whitespace, each word's punctuation made spaces, each word's terms by the
/// analyzer, sorted; a word with no term (punctuation or stopwords only) dropped, and a word
/// whose terms an earlier one had (`Relays` after `relay`) counted once. In the order of their
/// terms. Each word must match as a whole, every one of its terms, in one field.
pub fn query_words(text: &SearchText) -> Vec<Vec<String>> {
    let mut distinct = BTreeSet::new();
    for word in text.as_str().split_whitespace() {
        let mut terms = terms(word);
        terms.sort();
        terms.dedup();
        if !terms.is_empty() {
            distinct.insert(terms);
        }
    }
    distinct.into_iter().collect()
}

/// The analyzer as a tantivy tokenizer, registered under [`TOKENIZER`].
#[derive(Debug, Clone, Default)]
pub(crate) struct Words;

/// The name the index's text fields give their tokenizer.
pub(crate) const TOKENIZER: &str = "muster-words";

impl Tokenizer for Words {
    type TokenStream<'a> = Terms;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Terms {
        Terms {
            tokens: Tokens::new(text),
            current: Token::default(),
        }
    }
}

/// The terms of one text, as tantivy reads them, made one at a time.
#[derive(Debug)]
pub(crate) struct Terms {
    tokens: Tokens,
    current: Token,
}

impl TokenStream for Terms {
    fn advance(&mut self) -> bool {
        let Some(token) = self.tokens.next_token() else {
            return false;
        };
        // No offsets are indexed, nor positions: only the terms and their frequencies. A
        // token starts at `usize::MAX`, tantivy's way to make the first position 0.
        self.current.position = self.current.position.wrapping_add(1);
        self.current.text = term(token);
        true
    }

    fn token(&self) -> &Token {
        &self.current
    }

    fn token_mut(&mut self) -> &mut Token {
        &mut self.current
    }
}

#[cfg(test)]
mod tests {
    use muster_core::STOPWORDS as CORE_STOPWORDS;

    use super::*;

    #[test]
    fn the_stopword_regex_lists_muster_core_s_stopwords() {
        let inner = STOPWORDS
            .strip_prefix(r"(?i)\b(?:")
            .and_then(|s| s.strip_suffix(r")\b"))
            .unwrap();
        assert_eq!(inner.split('|').collect::<Vec<_>>(), CORE_STOPWORDS);
    }

    #[test]
    fn terms_split_letters_from_digits_after_the_stopwords_go() {
        for (text, want) in [
            (
                "The relay fails in the reaper",
                &["relay", "fail", "reaper"][..],
            ),
            ("?!", &[]),
            ("relay ?!", &["relay"]),
            ("p0-2", &["p", "0", "2"]),
            ("p0", &["p", "0"]),
            ("IPv6", &["ipv", "6"]),
            ("the1", &["the", "1"]),
            ("1the", &["1", "the"]),
            ("a-b", &["b"]),
            ("the_relay", &["relay"]),
            ("THE \u{2014} In", &[]),
            ("theme", &["theme"]),
            ("there's", &["s"]),
            ("caf\u{e9} is open", &["caf\u{e9}", "open"]),
            ("\u{17f}uch \u{212a}elvin", &["kelvin"]),
            ("\u{b2}the\u{b2}", &["\u{b2}", "\u{b2}"]),
            (
                "\u{2160}\u{2161} into \u{216b}",
                &["\u{2170}\u{2171}", "\u{217b}"],
            ),
            ("relay relay", &["relay", "relay"]),
        ] {
            assert_eq!(terms(text), want, "{text:?}");
        }
    }

    #[test]
    fn a_term_longer_than_tantivy_keeps_is_cut_at_a_character_boundary() {
        let long = "\u{e9}".repeat(MAX_TERM_BYTES);
        let terms = terms(&long);
        assert_eq!(terms.len(), 1);
        assert!(terms[0].len() <= MAX_TERM_BYTES && terms[0].len() > MAX_TERM_BYTES - 4);
        assert!(long.starts_with(terms[0].as_str()));
    }

    #[test]
    fn query_words_are_split_at_whitespace_sorted_and_counted_once() {
        let words = |s: &str| query_words(&SearchText::new(s).unwrap());
        assert_eq!(words("relay outage"), [["outag"], ["relay"]]);
        assert_eq!(words("outage relay Relays relay?"), [["outag"], ["relay"]]);
        assert_eq!(words("restart the relay ?!"), [["relay"], ["restart"]]);
        assert_eq!(words("p0-2"), [["0", "2", "p"]]);
        assert_eq!(words("x_the_y"), [["x", "y"]]);
        assert_eq!(words("relay-relay"), [["relay"]]);
    }

    /// Every character the first regex keeps is a letter or a digit to the tokenizer, which
    /// reads them with the standard library's tables, as SurrealDB's `class` tokenizer does: so
    /// a token never holds a character SurrealDB's tokenizer would drop (its class `Other`).
    /// The other way they differ: the regex's tables (`regex-syntax` 0.8.11 and 0.8.12, which
    /// SurrealDB 4.0.1's release and this workspace build) are Unicode 16's, and a letter
    /// Unicode 17 added is a space to the regex in both, before any tokenizer reads it.
    #[test]
    fn every_character_the_first_regex_keeps_is_a_letter_or_a_digit_to_the_tokenizer() {
        let punctuation = Regex::new(&format!("^{PUNCTUATION}$")).unwrap();
        let mut buf = [0; 4];
        let neither: Vec<char> = (0..=u32::from(char::MAX))
            .filter_map(char::from_u32)
            .filter(|&c| !punctuation.is_match(c.encode_utf8(&mut buf)))
            .filter(|&c| !(c.is_alphabetic() || c.is_numeric()))
            .collect();
        assert!(neither.is_empty(), "{neither:?}");
    }

    #[test]
    fn the_tokenizer_gives_tantivy_the_terms() {
        let mut words = Words;
        let mut stream = words.token_stream("The Relays in p0");
        let mut seen = Vec::new();
        while stream.advance() {
            seen.push((stream.token().position, stream.token().text.clone()));
        }
        assert_eq!(
            seen,
            [
                (0, "relay".to_owned()),
                (1, "p".to_owned()),
                (2, "0".to_owned())
            ]
        );
    }
}
