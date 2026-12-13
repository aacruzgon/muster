//! What the `words` analyzer does with punctuation and stopwords, because three documents rest
//! on it (docs/cli-and-api.md#search, docs/data-model.md#search, `SearchText`). The first
//! migration's analyzer keeps a run of ASCII punctuation as a term of its own, and drops only the
//! symbols it can't classify; `0009_stopwords` gives it a function that makes every character
//! that is neither a letter nor a digit a space and drops `muster_core::STOPWORDS`, so it reads
//! a text as the store reads a search's words. If SurrealDB or the migrations change that, these
//! tests fail, and the rules that `SearchText` and the store apply are to be decided again.
//!
//! `0010_search_long_text` redefines that function so that it reads text over 1 MiB, which
//! 0009's refused (GitHub #429): the last tests check that it reads every text 0009's read as
//! 0009's did, byte for byte, so the indexes 0009 built need no rebuild, and a longer text as
//! 0009's would have read it without SurrealDB's 1 MiB limit on `string::replace`.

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

/// The `words` analyzer as the migrations leave it: 0009's, with the function
/// `0010_search_long_text` redefines.
fn current_analyzer() -> String {
    assert_eq!(
        MIGRATIONS.len(),
        10,
        "a later migration may change the analyzer"
    );
    stopword_analyzer() + MIGRATIONS[9].text()
}

#[test]
fn the_words_analyzer_drops_punctuation_and_stopwords_as_the_store_does() {
    let define = current_analyzer();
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

// ---------------------------------------------------------------------------------------------
// Text over 1 MiB (`0010_search_long_text`)
// ---------------------------------------------------------------------------------------------

/// SurrealDB 4.0.1's limit on what `string::replace` may make, which 0009's function hit.
const LIMIT: usize = 1 << 20;

/// The characters 0010's function cleans at a time.
const PIECE: usize = 131_072;

/// The audit's inputs for 0009 (PR #420), and a few more: punctuation, case, other scripts,
/// stopwords alone and inside other words, and the characters that are numbers but no word
/// characters for the regex (`²`, `½`), next to which a stopword still stands alone.
const INPUTS: [&str; 44] = [
    "",
    " ",
    "?!",
    "relay?!",
    "The relay fails in the reaper",
    "THE \u{2014} In",
    "\u{c9}t\u{e9} AND caf\u{e9}",
    "\u{4e2d}\u{6587} the \u{4e2d}\u{6587}",
    "\u{2160}\u{2161} into \u{216b}",
    "a\u{200d}b the\u{a0}relay\u{2028}in",
    "it\u{2019}s isn\u{2019}t",
    "then into therein nothing anode",
    "isn't in-house state-of-the-art",
    "x_the_y the_relay",
    "ins ons as is",
    "p0-2 a-b",
    "theme thE ThE tHe",
    "there's their these they this",
    "\u{b2}the\u{b2} \u{bd}a\u{bd} the\u{b2}",
    "\u{301}the \u{1f600}in\u{1f600}",
    "\u{17f}uch \u{212a}elvin",
    "no not of on or such that",
    "to was will with",
    "a an and are as at be but by for if",
    "\u{5d0}\u{5d1} \u{3b1}\u{3b2} \u{ff21}\u{ff22}",
    "\u{1d400}\u{1d401} \u{24d0}",
    "\u{663}\u{664} 7 Z",
    "tab\tnew\nline\r\n",
    "...the...",
    "(the).",
    "[in]",
    "relay__outage",
    "a",
    "A",
    "the",
    "into",
    "IN",
    "end.",
    "-the-",
    "#a #b",
    "$100 +5",
    "can't won't",
    "The Relay, in the end-of-day report #42",
    "\u{2014}\u{2014}\u{2014}",
];

/// The tokens the input text is made of, at random: words, stopwords, punctuation, other
/// scripts, numbers that are no word characters, whitespace of several kinds.
const TOKENS: [&str; 40] = [
    "relay",
    "outage",
    "The",
    "the",
    "in",
    "a",
    "AND",
    "into",
    "then",
    "is",
    "of",
    "to",
    "th\u{e9}me",
    "caf\u{e9}",
    "\u{4e2d}\u{6587}",
    "\u{b2}",
    "the\u{b2}",
    "\u{bd}a",
    "\u{216b}",
    "x_the_y",
    "isn't",
    "in-house",
    "state-of-the-art",
    "p0-2",
    "?!",
    "...",
    "\u{2014}",
    "\u{1f600}",
    "\u{301}",
    "\u{200d}",
    "\u{a0}",
    "\u{2028}",
    "\u{2019}",
    "therein",
    "anode",
    "\u{17f}uch",
    "42",
    "\t",
    "\n",
    "#",
];

/// What sits on the cuts between the pieces 0010's function cleans, and how many of its
/// characters fall before the cut: a run of punctuation, a stopword and a longer word split by
/// the cut, a stopword that ends or starts at it, characters of several bytes, a space.
const ON_CUTS: [(&str, usize); 11] = [
    ("!!!???", 3),
    (" the ", 2),
    (" theme ", 4),
    (" a", 2),
    ("in ", 0),
    ("\u{4e2d}\u{6587}\u{4e2d}\u{6587}", 2),
    (" ", 1),
    ("\u{b2}the", 3),
    ("...", 0),
    ("x, ", 1),
    (" relay__the", 9),
];

/// A text of about `bytes` bytes, at random from `seed`, with [`ON_CUTS`] on its cuts.
fn text(seed: u64, bytes: usize) -> String {
    let mut random = fastrand::Rng::with_seed(seed);
    let mut out = String::new();
    let mut chars = 0;
    let mut cut = PIECE;
    let mut on_cut = 0;
    while out.len() < bytes {
        if chars + 40 >= cut {
            let (pattern, before) = ON_CUTS[on_cut % ON_CUTS.len()];
            on_cut += 1;
            while chars < cut - before {
                out.push(' ');
                chars += 1;
            }
            out.push_str(pattern);
            chars += pattern.chars().count();
            cut += PIECE;
            continue;
        }
        let token = TOKENS[random.usize(..TOKENS.len())];
        out.push_str(token);
        chars += token.chars().count();
        let sep = match random.u8(..10) {
            0 => "",
            1 => ", ",
            _ => " ",
        };
        out.push_str(sep);
        chars += sep.chars().count();
    }
    out
}

/// A database with 0009's function as `fn::words_0009`, and the current analyzer.
async fn functions() -> surrealdb::Surreal<surrealdb::engine::any::Any> {
    let db = connect("mem://").await.unwrap();
    db.use_ns("muster").use_db("main").await.unwrap();
    let analyzer = stopword_analyzer();
    let start = analyzer.find("DEFINE FUNCTION").unwrap();
    let end = start + analyzer[start..].find("\n};\n").unwrap() + "\n};\n".len();
    let old = &analyzer[start..end];
    assert!(old.contains("fn::search_words("), "{old}");
    db.query(old.replace("fn::search_words(", "fn::words_0009("))
        .await
        .unwrap()
        .check()
        .unwrap();
    db.query(current_analyzer()).await.unwrap().check().unwrap();
    db
}

/// `fn::<name>` of `text`, or SurrealDB's error.
async fn call(
    db: &surrealdb::Surreal<surrealdb::engine::any::Any>,
    name: &str,
    text: &str,
) -> Result<String, String> {
    let mut reply = db
        .query(format!("RETURN fn::{name}($text)"))
        .bind(("text", text.to_owned()))
        .await
        .map_err(|e| e.to_string())?;
    reply
        .take::<Option<String>>(0)
        .map(Option::unwrap_or_default)
        .map_err(|e| e.to_string())
}

/// Every text 0009's function read, 0010's reads the same, byte for byte: the inputs, random
/// texts of every size up to 1 MiB, and texts over 1 MiB whose punctuation, made spaces, leaves
/// at most 1 MiB, which 0009's read too. So the terms the indexes hold from 0009 are the ones
/// 0010 would give them, and they need no rebuild.
#[test]
fn the_function_reads_every_text_0009s_read_as_it_did() {
    run(|| async {
        let db = functions().await;
        let mut texts: Vec<String> = INPUTS.iter().map(|&t| t.to_owned()).collect();
        for (seed, bytes) in (0..).zip([10, 100, 1_000, 10_000, 200_000, 600_000, 1_040_000]) {
            texts.push(text(seed, bytes));
        }
        // Exactly 1 MiB, and over it with a run of punctuation across every cut.
        let mut exact = text(7, LIMIT - 64);
        while exact.len() < LIMIT {
            exact.push('z');
        }
        texts.push(exact);
        let mut dotted = String::new();
        while dotted.len() < LIMIT + LIMIT / 2 {
            dotted.push_str("relay the..........., in ");
        }
        texts.push(dotted);
        for text in &texts {
            let old = call(&db, "words_0009", text).await;
            assert!(old.is_ok(), "{} bytes: {old:?}", text.len());
            assert!(
                call(&db, "search_words", text).await == old,
                "{} bytes: {:?}",
                text.len(),
                text.get(..80)
            );
        }
    });
}

/// Text that is only spaces and what [`fn::search_words`] leaves of words, its spaces
/// made one: the analyzer's tokenizers read the same tokens from it either way.
fn tokens_of(spaced: &str) -> String {
    spaced
        .split(' ')
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// What 0009's function would make of `text` without the 1 MiB limit: it reads the text in
/// stretches of under 1 MiB cut at spaces, which it reads as it reads the whole but for where
/// its spaces fall, since a stopword it drops is a whole word.
async fn unlimited(db: &surrealdb::Surreal<surrealdb::engine::any::Any>, text: &str) -> String {
    let mut out = Vec::new();
    let mut stretch = String::new();
    for word in text.split(' ') {
        if stretch.len() + word.len() + 1 > LIMIT / 2 {
            out.push(call(db, "words_0009", &stretch).await.unwrap());
            stretch.clear();
        }
        stretch.push(' ');
        stretch.push_str(word);
    }
    out.push(call(db, "words_0009", &stretch).await.unwrap());
    tokens_of(&out.join(" "))
}

/// A text over 1 MiB, which 0009's function refused, 0010's reads as 0009's would have without
/// the limit, up to the request limit of 4 MiB: with runs of punctuation, stopwords, words and
/// characters of several bytes across the cuts between its pieces, and one of 1.2 MiB whose
/// punctuation leaves at most 1 MiB. And the analyzer gives such a text its terms, where 0009's
/// failed.
#[test]
fn text_over_1_mib_reads_as_0009s_function_would_have_without_the_limit() {
    run(|| async {
        let db = functions().await;
        let mut texts = vec![
            text(11, LIMIT + LIMIT / 2),
            text(12, 4 * LIMIT - 1024),
            // A run of letters and digits longer than a piece, with no space in it.
            format!(
                "{} {} relay the end",
                text(13, LIMIT),
                "relay42".repeat(50_000)
            ),
        ];
        let mut punctuated = String::new();
        while punctuated.len() < LIMIT + LIMIT / 5 {
            punctuated.push_str("in the relay?!?!?!?!?!?!?!?!, ");
        }
        texts.push(punctuated);
        for text in &texts {
            assert!(text.len() > LIMIT, "{}", text.len());
            let new = call(&db, "search_words", text).await.unwrap();
            if !text.starts_with("in the relay") {
                let refused = call(&db, "words_0009", text).await.unwrap_err();
                assert!(
                    refused.contains("Output must not exceed 1048576 bytes"),
                    "{refused}"
                );
            }
            assert!(
                tokens_of(&new) == unlimited(&db, text).await,
                "{} bytes: {:?}",
                text.len(),
                text.get(..80)
            );
        }
        // One over 1 MiB, which no stretch cut at spaces can hold.
        let long = "relay42".repeat(160_000);
        assert_eq!(
            tokens_of(
                &call(&db, "search_words", &format!("{long} the end"))
                    .await
                    .unwrap()
            ),
            format!("{long} end")
        );

        let mut reply = db
            .query("RETURN search::analyze('words', $text)")
            .bind(("text", texts[1].clone()))
            .await
            .unwrap();
        let terms: Vec<String> = reply.take(0).unwrap();
        assert!(terms.len() > 400_000, "{}", terms.len());
        for term in [
            "relay",
            "outag",
            "th\u{e9}me",
            "caf\u{e9}",
            "\u{4e2d}\u{6587}",
        ] {
            assert!(terms.iter().any(|t| t == term), "{term}");
        }
    });
}
