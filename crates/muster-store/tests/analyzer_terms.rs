//! What the `words` analyzer of the migration does with punctuation, because three documents
//! rest on it (docs/cli-and-api.md#search, docs/data-model.md#search, `SearchText`): the
//! analyzer keeps a run of ASCII punctuation as a term of its own, and drops only the symbols
//! it can't classify. If SurrealDB or the migration changes that, this test fails, and the
//! rule that `SearchText` and the store apply to punctuation is to be decided again.

#[path = "support/runtime.rs"]
mod runtime;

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
