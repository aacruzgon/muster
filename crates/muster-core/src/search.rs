//! Full-text search over titles, bodies and notes (docs/cli-and-api.md, `muster
//! search`; docs/spikes/p0-2.md).

use core::fmt;
use core::str::FromStr;

use serde::{Deserialize, Serialize};

/// The words `muster search` looks for: never empty or only whitespace. An empty
/// query would find nothing, which can't be told from "nothing matches", so it is bad
/// input (exit 1) before the database is asked.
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
}

impl SearchText {
    /// Validates search text.
    ///
    /// # Errors
    /// When the text is empty or only whitespace.
    pub fn new(s: impl Into<String>) -> Result<Self, SearchTextError> {
        let s = s.into();
        if s.trim().is_empty() {
            return Err(SearchTextError::Blank);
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
    use super::*;

    #[test]
    fn blank_text_is_refused() {
        for s in ["", " ", "\t\n", "   "] {
            assert_eq!(SearchText::new(s), Err(SearchTextError::Blank), "{s:?}");
            assert_eq!(s.parse::<SearchText>(), Err(SearchTextError::Blank));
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
