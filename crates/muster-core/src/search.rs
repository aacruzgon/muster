//! Full-text search over titles, bodies and notes (docs/cli-and-api.md, `muster
//! search`; docs/spikes/p0-2.md).

use core::fmt;
use core::str::FromStr;

use serde::{Deserialize, Serialize};

/// The words `muster search` looks for: at least one letter or digit, so never empty,
/// only whitespace or only punctuation. A query with no word in it would find nothing,
/// which can't be told from "nothing matches", and punctuation alone is no word to look
/// for. It is bad input (exit 1) before the database is asked.
///
/// The `words` analyzer reads punctuation as this crate does: since migration
/// `0009_stopwords` it makes every character that is neither a letter nor a digit a space
/// before its tokenizers run, so punctuation is never a term.
///
/// A word of only punctuation *among* real words is not refused: the store drops it, so
/// `relay ?!` searches for `relay`.
///
/// Text whose every word is a [stopword](STOPWORDS), such as `the` or `in a`, is refused too
/// ([`SearchTextError::OnlyStopwords`]): search ignores those words, as the analyzer doesn't
/// index them, so there would be nothing to look for. A stopword among other words is kept as
/// given, and the store drops it: `restart the relay` searches for `restart` and `relay`.
///
/// Text longer than [`MAX_SEARCH_BYTES`], or with more than [`MAX_SEARCH_WORDS`] words, is
/// refused as well ([`SearchTextError::TooLong`], [`SearchTextError::TooManyWords`]): each
/// word is a term the index looks up and scores in every task that has it, so a query's cost
/// grows with its words, and one of 15,176 words (60 KB) took `musterd` to 473 MiB (the
/// audit of #456). A word here is cut as the analyzer cuts its terms: at every character that
/// is neither a letter nor a digit, and where letters meet digits, so `IPv6` is two.
///
/// ```
/// use muster_core::{SearchText, SearchTextError};
///
/// assert!(SearchText::new("relay ?!").is_ok());
/// assert!(SearchText::new("the relay").is_ok());
/// assert_eq!(SearchText::new("?!"), Err(SearchTextError::NoWord));
/// assert_eq!(SearchText::new("In the"), Err(SearchTextError::OnlyStopwords));
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SearchText(String);

/// Search text that can't be searched for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SearchTextError {
    /// The text is empty or only whitespace.
    #[error("search text is empty")]
    Blank,
    /// The text has no letter or digit, so there is no word to look for.
    #[error("search text has no letter or digit")]
    NoWord,
    /// Every word of the text is a stopword ([`STOPWORDS`]), which search ignores.
    #[error("search text has only words that search ignores, such as \"the\", \"a\" or \"in\"")]
    OnlyStopwords,
    /// The text is longer than [`MAX_SEARCH_BYTES`].
    #[error("search text is longer than {MAX_SEARCH_BYTES} bytes")]
    TooLong,
    /// The text has more than [`MAX_SEARCH_WORDS`] words.
    #[error("search text has more than {MAX_SEARCH_WORDS} words: search for fewer")]
    TooManyWords,
}

/// The most bytes search text may hold (GitHub #455).
pub const MAX_SEARCH_BYTES: usize = 4096;

/// The most words search text may hold, cut as the analyzer cuts its terms (GitHub #455).
pub const MAX_SEARCH_WORDS: usize = 64;

/// How many words `text` holds, cut as the analyzer cuts terms: at every character that is
/// neither a letter nor a digit, and where letters meet digits.
fn word_count(text: &str) -> usize {
    let mut count = 0;
    let mut last = None;
    for c in text.chars() {
        let class = if c.is_alphabetic() {
            Some(true)
        } else if c.is_numeric() {
            Some(false)
        } else {
            None
        };
        if class.is_some() && class != last {
            count += 1;
        }
        last = class;
    }
    count
}

/// The words full-text search ignores: English function words that are in nearly every task
/// and note, so looking for one would read the whole index and find every task (GitHub #415).
/// The list is Lucene's English stopword set. Migration `0009_stopwords` gives the `words`
/// analyzer the same list, so these words are neither indexed nor looked for; a test keeps
/// the two lists equal.
///
/// A stopword is a whole word of letters, in any case: `the` and `The` are stopwords, `there's`
/// holds the stopword `there`, and `theme` holds none. A word is cut at every character that is
/// neither a letter nor a digit, as the analyzer reads it.
pub const STOPWORDS: [&str; 33] = [
    "a", "an", "and", "are", "as", "at", "be", "but", "by", "for", "if", "in", "into", "is", "it",
    "no", "not", "of", "on", "or", "such", "that", "the", "their", "then", "there", "these",
    "they", "this", "to", "was", "will", "with",
];

/// Whether `word`, a run of letters and digits, is a [stopword](STOPWORDS), in any case.
///
/// ```
/// use muster_core::is_stopword;
///
/// assert!(is_stopword("The"));
/// assert!(!is_stopword("theme"));
/// ```
pub fn is_stopword(word: &str) -> bool {
    STOPWORDS
        .binary_search(&word.to_lowercase().as_str())
        .is_ok()
}

/// Whether every word of `text`, cut at each character that is neither a letter nor a digit,
/// is a stopword. Text with no word at all is not.
fn only_stopwords(text: &str) -> bool {
    let mut words = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .peekable();
    words.peek().is_some() && words.all(is_stopword)
}

impl SearchText {
    /// Validates search text.
    ///
    /// # Errors
    /// When the text is empty or only whitespace ([`SearchTextError::Blank`]), has no
    /// letter or digit in it ([`SearchTextError::NoWord`]), has only stopwords
    /// ([`SearchTextError::OnlyStopwords`]), or is too long ([`SearchTextError::TooLong`],
    /// [`SearchTextError::TooManyWords`]).
    pub fn new(s: impl Into<String>) -> Result<Self, SearchTextError> {
        let s = s.into();
        if s.len() > MAX_SEARCH_BYTES {
            return Err(SearchTextError::TooLong);
        }
        if s.trim().is_empty() {
            return Err(SearchTextError::Blank);
        }
        if word_count(&s) > MAX_SEARCH_WORDS {
            return Err(SearchTextError::TooManyWords);
        }
        if !s.chars().any(char::is_alphanumeric) {
            return Err(SearchTextError::NoWord);
        }
        if only_stopwords(&s) {
            return Err(SearchTextError::OnlyStopwords);
        }
        Ok(Self(s))
    }

    /// The text, as given.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for SearchText {
    type Err = SearchTextError;
    fn from_str(s: &str) -> Result<Self, SearchTextError> {
        Self::new(s)
    }
}

impl TryFrom<String> for SearchText {
    type Error = SearchTextError;
    fn try_from(s: String) -> Result<Self, SearchTextError> {
        Self::new(s)
    }
}

impl From<SearchText> for String {
    fn from(t: SearchText) -> Self {
        t.0
    }
}

impl fmt::Display for SearchText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The most of a task's body, and of each of its notes, that search indexes: its first
/// characters, this many (GitHub #659; decided by the user on 2026-12-22, "index less"). The
/// whole text is stored and shown; a search doesn't find a word past here.
///
/// Every write indexes its text inside the store's 2 s deadline, and a replaced body is read
/// twice, to take the old terms out and put the new ones in: a 4 MiB body of base64 or of
/// words all different took 10 to 24 s on the loaded PC. At this cap it adds about 0.2 s to
/// the write. It is a round number with a wide margin under the deadline, chosen by the user,
/// not the most that fits: the audit of #764 replaced bodies indexed to twice this in at most
/// 0.57 s on `surrealkv:` (docs/search-index.md, "The cap on text"). A title is far shorter
/// and is indexed whole.
///
/// The number is in migration `0013_search_index_cap` too; a test keeps the two equal.
pub const INDEXED_CHARS: usize = 1 << 16;

/// The part of a body or a note that search indexes: its first [`INDEXED_CHARS`] characters
/// (Unicode scalar values, as SurrealDB's `string::slice` counts them), so never a part of a
/// character. A word the cut splits is indexed as far as the cut.
///
/// ```
/// use muster_core::{INDEXED_CHARS, indexed_part};
///
/// assert_eq!(indexed_part("after the outage"), "after the outage");
/// let long = "\u{e9}".repeat(INDEXED_CHARS + 1);
/// assert_eq!(indexed_part(&long), "\u{e9}".repeat(INDEXED_CHARS));
/// ```
pub fn indexed_part(text: &str) -> &str {
    // No more bytes than characters allowed: all of it, without counting.
    if text.len() <= INDEXED_CHARS {
        return text;
    }
    text.char_indices()
        .nth(INDEXED_CHARS)
        .map_or(text, |(at, _)| &text[..at])
}

/// Where a search hit matched: the fields in which any word of the search text was
/// found. A task is a hit only when every word appears somewhere in it, so a hit's
/// fields together cover every word, and one hit may name several fields. The order
/// of the variants (title, body, notes) is only the order a set of them is listed in;
/// it is not a ranking. Hits are ranked by their summed BM25 scores, which the store
/// tests only against SurrealDB (roadmap S6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SearchField {
    /// The task's title.
    Title,
    /// The task's body.
    Body,
    /// One or more of the task's notes.
    Notes,
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use proptest::test_runner::{Config as ProptestConfig, RngAlgorithm, RngSeed};

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 256,
            rng_algorithm: RngAlgorithm::ChaCha,
            rng_seed: RngSeed::Fixed(0x0C7),
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        /// Text is search text if and only if a letter or digit is in it and some word, cut at
        /// each character that is neither, is no stopword; the text is kept as given, and
        /// refused text says whether it was blank, only punctuation or only stopwords.
        #[test]
        fn text_is_search_text_iff_it_has_a_word_that_is_no_stopword(
            parts in prop::collection::vec(
                prop::sample::select(vec![
                    " ", "\t", "?", "!", "-", "\"", ";", "(", "*", "relay", "7", "caf\u{e9}",
                    "\u{4e2d}", "\u{2014}", "_", "\u{b2}", "a", "The", "IN", "x",
                ]),
                0..8,
            ),
        ) {
            let text: String = parts.concat();
            let has_word = text.chars().any(char::is_alphanumeric);
            let has_searched_word = text
                .split(|c: char| !c.is_alphanumeric())
                .any(|w| !w.is_empty() && !STOPWORDS.contains(&w.to_lowercase().as_str()));
            match SearchText::new(text.as_str()) {
                Ok(t) => {
                    prop_assert!(has_searched_word, "{:?}", text);
                    prop_assert_eq!(t.as_str(), text.as_str());
                }
                Err(e) => {
                    prop_assert!(!has_searched_word, "{:?}", text);
                    let expected = if text.trim().is_empty() {
                        SearchTextError::Blank
                    } else if !has_word {
                        SearchTextError::NoWord
                    } else {
                        SearchTextError::OnlyStopwords
                    };
                    prop_assert_eq!(e, expected, "{:?}", text);
                }
            }
        }
    }

    #[test]
    fn text_past_the_caps_is_refused() {
        let words = |n: usize| vec!["relay"; n].join(" ");
        assert!(SearchText::new(words(MAX_SEARCH_WORDS)).is_ok());
        assert_eq!(
            SearchText::new(words(MAX_SEARCH_WORDS + 1)),
            Err(SearchTextError::TooManyWords)
        );
        // Letters meeting digits are two words, as the analyzer cuts them.
        let mixed = "a1".repeat(MAX_SEARCH_WORDS / 2);
        assert!(SearchText::new(mixed.as_str()).is_ok());
        assert_eq!(
            SearchText::new(format!("{mixed}a")),
            Err(SearchTextError::TooManyWords)
        );
        assert_eq!(word_count("IPv6 p0, the1 caf\u{e9}"), 7);
        let long = "x".repeat(MAX_SEARCH_BYTES);
        assert!(SearchText::new(long.as_str()).is_ok());
        assert_eq!(
            SearchText::new(format!("{long}x")),
            Err(SearchTextError::TooLong)
        );
        assert!(serde_json::from_value::<SearchText>(words(65).into()).is_err());
    }

    #[test]
    fn blank_text_is_refused() {
        for s in ["", " ", "\t\n", "   "] {
            assert_eq!(SearchText::new(s), Err(SearchTextError::Blank), "{s:?}");
            assert_eq!(s.parse::<SearchText>(), Err(SearchTextError::Blank));
        }
    }

    #[test]
    fn text_with_no_letter_or_digit_is_refused() {
        for s in [
            "?!", "!", "...", " - ", "\"\"", "; --", "()", "\u{2014}", "*",
        ] {
            assert_eq!(SearchText::new(s), Err(SearchTextError::NoWord), "{s:?}");
            assert_eq!(
                s.parse::<SearchText>(),
                Err(SearchTextError::NoWord),
                "{s:?}"
            );
            assert!(
                serde_json::from_value::<SearchText>(s.into()).is_err(),
                "{s:?}"
            );
        }
        // One letter or digit is enough, wherever it is, and in any script; a punctuation
        // word among real words is kept as given (the store drops it).
        for s in [
            "x",
            "7",
            "?x?",
            "relay ?!",
            "?! relay",
            "caf\u{e9}",
            "\u{4e2d}",
            "!!1",
        ] {
            assert_eq!(SearchText::new(s).unwrap().as_str(), s);
        }
    }

    #[test]
    fn text_of_only_stopwords_is_refused_and_a_stopword_among_words_is_kept() {
        for s in [
            "the",
            "The",
            "IN THE",
            "a",
            "?a?",
            "in-the",
            "the_a",
            "to be or not to be",
        ] {
            assert_eq!(
                SearchText::new(s),
                Err(SearchTextError::OnlyStopwords),
                "{s:?}"
            );
            assert!(
                serde_json::from_value::<SearchText>(s.into()).is_err(),
                "{s:?}"
            );
        }
        for s in [
            "the relay",
            "fail in the reaper",
            "theme",
            "there's",
            "it's a",
            "a1",
            "\u{e0}",
            "the \u{4e2d}",
        ] {
            assert_eq!(SearchText::new(s).unwrap().as_str(), s);
        }
    }

    #[test]
    fn the_stopwords_are_sorted_lowercase_letters_with_no_repeat() {
        assert!(STOPWORDS.windows(2).all(|w| w[0] < w[1]), "{STOPWORDS:?}");
        for w in STOPWORDS {
            assert!(w.chars().all(|c| c.is_ascii_lowercase()), "{w:?}");
            assert!(is_stopword(w) && is_stopword(&w.to_uppercase()), "{w:?}");
        }
        assert!(!is_stopword("theme") && !is_stopword("relay") && !is_stopword(""));
    }

    #[test]
    fn text_is_kept_as_given() {
        let t = SearchText::new(" relay  packets ").unwrap();
        assert_eq!(t.as_str(), " relay  packets ");
        assert_eq!(t.to_string(), " relay  packets ");
    }

    #[test]
    fn serde_refuses_blank_text() {
        assert!(serde_json::from_str::<SearchText>(r#""  ""#).is_err());
        assert!(serde_json::from_str::<SearchText>(r#""?!""#).is_err());
        let t: SearchText = serde_json::from_str(r#""relay""#).unwrap();
        assert_eq!(serde_json::to_string(&t).unwrap(), r#""relay""#);
    }

    #[test]
    fn fields_list_as_title_body_notes() {
        assert!(SearchField::Title < SearchField::Body);
        assert!(SearchField::Body < SearchField::Notes);
        assert_eq!(
            serde_json::to_string(&[SearchField::Title, SearchField::Body, SearchField::Notes])
                .unwrap(),
            r#"["title","body","notes"]"#
        );
    }
}
