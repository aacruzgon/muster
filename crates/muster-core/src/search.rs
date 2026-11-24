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
/// This is this crate's rule, not the analyzer's: the `words` analyzer (the `blank` and
/// `class` tokenizers) keeps a run of ASCII punctuation as a term of its own (`?!` is the
/// term `?!`) and drops only the symbols it can't classify (`—`, an emoji). One rule for
/// all punctuation is simpler than one that follows the analyzer's character classes.
///
/// A word of only punctuation *among* real words is not refused: the store drops it, so
/// `relay ?!` searches for `relay`.
///
/// ```
/// use muster_core::{SearchText, SearchTextError};
///
/// assert!(SearchText::new("relay ?!").is_ok());
/// assert_eq!(SearchText::new("?!"), Err(SearchTextError::NoWord));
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
}

impl SearchText {
    /// Validates search text.
    ///
    /// # Errors
    /// When the text is empty or only whitespace ([`SearchTextError::Blank`]), or has no
    /// letter or digit in it ([`SearchTextError::NoWord`]).
    pub fn new(s: impl Into<String>) -> Result<Self, SearchTextError> {
        let s = s.into();
        if s.trim().is_empty() {
            return Err(SearchTextError::Blank);
        }
        if !s.chars().any(char::is_alphanumeric) {
            return Err(SearchTextError::NoWord);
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

        /// Text is search text if and only if a letter or digit is in it; the text is kept
        /// as given, and refused text says whether it was blank or only punctuation.
        #[test]
        fn text_is_search_text_iff_it_has_a_letter_or_digit(
            parts in prop::collection::vec(
                prop::sample::select(vec![
                    " ", "\t", "?", "!", "-", "\"", ";", "(", "*", "relay", "7", "caf\u{e9}",
                    "\u{4e2d}", "\u{2014}", "_", "\u{b2}", "a",
                ]),
                0..8,
            ),
        ) {
            let text: String = parts.concat();
            let has_word = text.chars().any(char::is_alphanumeric);
            match SearchText::new(text.as_str()) {
                Ok(t) => {
                    prop_assert!(has_word, "{:?}", text);
                    prop_assert_eq!(t.as_str(), text.as_str());
                }
                Err(e) => {
                    prop_assert!(!has_word, "{:?}", text);
                    let expected = if text.trim().is_empty() {
                        SearchTextError::Blank
                    } else {
                        SearchTextError::NoWord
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
            "a",
            "7",
            "?a?",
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
