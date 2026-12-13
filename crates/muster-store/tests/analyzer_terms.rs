//! What the `words` analyzer does with punctuation and stopwords, because three documents rest
//! on it (docs/cli-and-api.md#search, docs/data-model.md#search, `SearchText`). The first
//! migration's analyzer keeps a run of ASCII punctuation as a term of its own, and drops only the
//! symbols it can't classify; `0009_stopwords` gives it a function that makes every character
//! that is neither a letter nor a digit a space and drops `muster_core::STOPWORDS`, so it reads
//! a text as the store reads a search's words. If SurrealDB or the migrations change that, these
//! tests fail, and the rules that `SearchText` and the store apply are to be decided again.

#[path = "support/runtime.rs"]
mod runtime;

use muster_core::STOPWORDS;
use muster_store::schema::MIGRATIONS;
use runtime::run;
use surrealdb::engine::any::connect;
use surrealdb::types::Value;

#[test]
fn the_words_analyzer_keeps_ascii_punctuation_as_a_term_and_drops_unclassified_symbols() {
    let migration = MIGRATIONS[0].text();
    let define = migration
        .lines()
        .find(|l| l.starts_with("DEFINE ANALYZER"))
        .expect("the migration defines the analyzer")
        .to_owned();
    run(move || async move {
        let db = connect("mem://").await.unwrap();
        db.use_ns("muster").use_db("main").await.unwrap();
        db.query(define).await.unwrap().check().unwrap();
        let terms = |text: &'static str| {
            let db = db.clone();
            async move {
                let mut reply = db
                    .query("RETURN search::analyze('words', $text)")
                    .bind(("text", text.to_owned()))
                    .await
                    .unwrap();
                let value: Value = reply.take(0).unwrap();
                format!("{value:?}")
            }
        };
        // ASCII punctuation is a term of its own, in a run, and splits the words around it.
        assert!(terms("?!").await.contains(r#"String("?!")"#));
        assert!(terms("relay ?!").await.contains(r#"String("?!")"#));
        assert!(terms("a-b").await.contains(r#"String("-")"#));
        // A symbol the analyzer can't classify has no term at all.
        for text in ["\u{2014}", "\u{2026}", "\u{1f600}"] {
            assert_eq!(terms(text).await, "Array(Array([]))", "{text:?}");
        }
    });
}

/// The function and the analyzer `0009_stopwords` defines, without its index.
fn stopword_analyzer() -> String {
    MIGRATIONS[8].requests()[0]
        .split_inclusive(";\n")
        .filter(|statement| !statement.contains(" INDEX "))
        .collect()
}

#[test]
fn the_words_analyzer_drops_punctuation_and_stopwords_as_the_store_does() {
    let define = stopword_analyzer();
    assert!(define.contains("DEFINE ANALYZER OVERWRITE words FUNCTION fn::search_words"));
    run(move || async move {
        let db = connect("mem://").await.unwrap();
        db.use_ns("muster").use_db("main").await.unwrap();
        db.query(define).await.unwrap().check().unwrap();
        let terms = |text: String| {
            let db = db.clone();
            async move {
                let mut reply = db
                    .query("RETURN search::analyze('words', $text)")
                    .bind(("text", text))
                    .await
                    .unwrap();
                let terms: Vec<String> = reply.take(0).unwrap();
                terms
            }
        };
        for (text, want) in [
            (
                "The relay fails in the reaper",
                &["relay", "fail", "reaper"][..],
            ),
            ("?!", &[]),
            ("relay ?!", &["relay"]),
            ("fail?", &["fail"]),
            ("p0-2", &["p", "0", "2"]),
            ("a-b", &["b"]),
            ("the_relay", &["relay"]),
            ("THE \u{2014} In", &[]),
            ("theme", &["theme"]),
            ("there's", &["s"]),
            ("caf\u{e9} is open", &["caf\u{e9}", "open"]),
        ] {
            assert_eq!(terms(text.to_owned()).await, want, "{text:?}");
        }
        for word in STOPWORDS {
            for text in [word.to_owned(), word.to_uppercase(), format!("({word}).")] {
                assert_eq!(terms(text.clone()).await, [""; 0], "{text:?}");
            }
        }
    });
}
