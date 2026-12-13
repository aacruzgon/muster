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
    /// letter or digit in it ([`SearchTextError::NoWord`]), or has only stopwords
    /// ([`SearchTextError::OnlyStopwords`]).
    pub fn new(s: impl Into<String>) -> Result<Self, SearchTextError> {
        let s = s.into();
        if s.trim().is_empty() {
            return Err(SearchTextError::Blank);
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
