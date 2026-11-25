//! The `words` analyzer, as Rust: `blank, class` tokenizers, then `lowercase` and
//! `snowball(english)`. Used for the query generator's document frequencies and for the
//! in-memory index (approach R). `class` makes a term of each run of letters, of digits and of
//! ASCII punctuation, and drops whitespace and every other character (docs/data-model.md,
//! "Search"); the in-memory index checks its scores against SurrealDB's on a sample.

use rust_stemmers::{Algorithm, Stemmer};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Letter,
    Digit,
    Punct,
}

fn class(c: char) -> Option<Class> {
    if c.is_alphabetic() {
        Some(Class::Letter)
    } else if c.is_numeric() {
        Some(Class::Digit)
    } else if c.is_ascii_punctuation() {
        Some(Class::Punct)
    } else {
        None
    }
}

pub struct Analyzer {
    stemmer: Stemmer,
}

impl Default for Analyzer {
    fn default() -> Self {
        Self {
            stemmer: Stemmer::create(Algorithm::English),
        }
    }
}

impl Analyzer {
    /// Every term of `text`, in order, punctuation runs included.
    pub fn terms(&self, text: &str, out: &mut Vec<String>) {
        let mut run = String::new();
        let mut run_class = None;
        let mut flush = |run: &mut String, out: &mut Vec<String>| {
            if !run.is_empty() {
                let lower = run.to_lowercase();
                out.push(self.stemmer.stem(&lower).into_owned());
                run.clear();
            }
        };
        for c in text.chars() {
            let k = class(c);
            if k != run_class || k.is_none() {
                flush(&mut run, out);
            }
            run_class = k;
            if k.is_some() {
                run.push(c);
            }
        }
        flush(&mut run, out);
    }

    /// The term one plain word (letters or digits only) analyzes to.
    pub fn stem(&self, word: &str) -> String {
        self.stemmer.stem(&word.to_lowercase()).into_owned()
    }
}

/// Whether a term is a word a person would search for: letters, at least three.
pub fn searchable(term: &str) -> bool {
    term.len() >= 3 && term.chars().all(char::is_alphabetic)
}
