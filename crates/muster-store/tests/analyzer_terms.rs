//! What the `words` analyzer does with punctuation and stopwords, because three documents rest
//! on it (docs/cli-and-api.md#search, docs/data-model.md#search, `SearchText`). The first
//! migration's analyzer keeps a run of ASCII punctuation as a term of its own, and drops only the
//! symbols it can't classify; `0009_stopwords` gives it a function that makes every character
//! that is neither a letter nor a digit a space and drops `muster_core::STOPWORDS`, so it reads
//! a text as the store reads a search's words. If SurrealDB or the migrations change that, these
//! tests fail, and the rules that `SearchText` and the store apply are to be decided again.
//!
//! `0014_search_index_cap` redefines that function so that it reads the first
//! `muster_core::INDEXED_CHARS` characters of a text, which is all that search indexes
//! (GitHub #659), and the search index's analyzer (`muster-search`) reads the same.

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
/// `0014_search_index_cap` redefines. `0015_notice_detail`, `0016_claim_lease`,
/// `0017_background_by_time`, `0018_task_created_by`, `0019_agent_orchestrator`,
/// `0020_roadmap`, `0021_event_archive_later`, `0022_note_source` and `0023_outside_withheld`
/// leave both alone.
fn current_analyzer() -> String {
    assert_eq!(
        MIGRATIONS.len(),
        23,
        "a later migration may change the analyzer"
    );
    let new = MIGRATIONS[13].requests()[0];
    let start = new.find("DEFINE FUNCTION").unwrap();
    let end = start + new[start..].find("\n};\n").unwrap() + "\n};\n".len();
    stopword_analyzer() + &new[start..end]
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
// Texts
// ---------------------------------------------------------------------------------------------

/// Where the test's long texts are cut from: 1 MiB, past the cap many times over.
const LIMIT: usize = 1 << 20;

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

/// A text of about `bytes` bytes, at random from `seed`.
fn text(seed: u64, bytes: usize) -> String {
    let mut random = fastrand::Rng::with_seed(seed);
    let mut out = String::new();
    while out.len() < bytes {
        out.push_str(TOKENS[random.usize(..TOKENS.len())]);
        out.push_str(match random.u8(..10) {
            0 => "",
            1 => ", ",
            _ => " ",
        });
    }
    out
}

/// A database with the current analyzer.
async fn functions() -> surrealdb::Surreal<surrealdb::engine::any::Any> {
    let db = connect("mem://").await.unwrap();
    db.use_ns("muster").use_db("main").await.unwrap();
    db.query(current_analyzer()).await.unwrap().check().unwrap();
    db
}

// ---------------------------------------------------------------------------------------------
// The search index's analyzer (`muster-search`, GitHub #455)
// ---------------------------------------------------------------------------------------------

/// Where letters meet digits, which S7's prototype read otherwise (PR #448's audit): SurrealDB
/// drops the stopwords before its `class` tokenizer splits letters from digits, so `the1` keeps
/// `the`, and splits `p0` and `IPv6`.
const LETTERS_AND_DIGITS: [&str; 14] = [
    "p0",
    "P0-2",
    "IPv6",
    "ipv6addr",
    "the1",
    "1the",
    "a1b2c3",
    "in2out",
    "x86_64",
    "v1.2.3-rc4",
    "caf\u{e9}42",
    "\u{2160}\u{2161}7",
    "\u{663}\u{664}abc",
    "Th3 r3lay",
];

/// The index's analyzer makes the terms SurrealDB's `words` analyzer makes, in the same order,
/// of the audit's inputs, of letters next to digits, and of random text up to 4 MiB, past the cap: so the
/// index holds what SurrealDB's full-text indexes hold, and a search asks it for the same terms.
#[test]
fn the_index_s_analyzer_makes_surrealdb_s_terms() {
    run(|| async {
        let db = functions().await;
        let analyze = |text: String| {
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
        let mut texts: Vec<String> = INPUTS
            .iter()
            .chain(&LETTERS_AND_DIGITS)
            .chain(&TOKENS)
            .map(|&t| t.to_owned())
            .collect();
        for word in STOPWORDS {
            texts.push(format!("{word} {} {word}1 1{word}", word.to_uppercase()));
        }
        let mut random = fastrand::Rng::with_seed(0x455);
        for _ in 0..300 {
            let mut text = String::new();
            for _ in 0..random.usize(1..30) {
                let pool: &[&str] = if random.bool() {
                    &TOKENS
                } else {
                    &LETTERS_AND_DIGITS
                };
                text.push_str(pool[random.usize(..pool.len())]);
                text.push_str([" ", "", "-", "\u{a0}"][random.usize(..4)]);
            }
            texts.push(text);
        }
        for (seed, bytes) in (0x455..).zip([1_000, 100_000, LIMIT + LIMIT / 2, 4 * LIMIT - 1024]) {
            texts.push(text(seed, bytes));
        }
        for text in texts {
            let want = analyze(text.clone()).await;
            assert!(
                muster_search::terms(&text) == want,
                "{} bytes: {:?}",
                text.len(),
                text.get(..80)
            );
        }
    });
}

/// A term over tantivy's limit, which SurrealDB keeps whole, the index cuts to its first
/// `MAX_TERM_BYTES` bytes; every other term is the same.
#[test]
fn a_term_over_tantivy_s_limit_is_cut() {
    run(|| async {
        let db = functions().await;
        let long = "relay42".repeat(20_000);
        let text = format!("the {long} end");
        let mut reply = db
            .query("RETURN search::analyze('words', $text)")
            .bind(("text", text.clone()))
            .await
            .unwrap();
        let mut want: Vec<String> = reply.take(0).unwrap();
        assert!(
            want.iter()
                .all(|t| t.len() <= muster_search::MAX_TERM_BYTES)
        );
        assert_eq!(muster_search::terms(&text), want);
        // Over the term limit, under the cap on the text indexed.
        let word = "z".repeat(muster_search::MAX_TERM_BYTES + 4);
        let mut reply = db
            .query("RETURN search::analyze('words', $text)")
            .bind(("text", word.clone()))
            .await
            .unwrap();
        want = reply.take(0).unwrap();
        assert_eq!(want, std::slice::from_ref(&word));
        assert_eq!(
            muster_search::terms(&word),
            [word[..muster_search::MAX_TERM_BYTES].to_owned()]
        );
    });
}

/// SurrealDB's terms of `text`, each cut as the index cuts a term over its limit.
fn cut(terms: Vec<String>) -> Vec<String> {
    terms
        .into_iter()
        .map(|mut term| {
            let mut end = term.len().min(muster_search::MAX_TERM_BYTES);
            while !term.is_char_boundary(end) {
                end -= 1;
            }
            term.truncate(end);
            term
        })
        .collect()
}

/// Pieces of adversarial text (the audit of #456): stopwords in odd case next to digits, `²`,
/// marks, joiners, underscores and apostrophes; characters whose case mapping changes their
/// length or folds to ASCII (`İ`, `ẞ`, `ﬁ`, `K`, `ſ`, `Σ`); numbers that are letters
/// (`Ⅻ`, `ⅻ`) or no word characters (`½`, `①`); digits of other scripts; whitespace that the
/// regex and the tokenizer might read apart (U+85, U+1680, U+3000, U+FEFF, U+180E).
const ADVERSARIAL: [&str; 48] = [
    "ThE1",
    "1tHe",
    "the\u{b2}",
    "\u{b2}THE",
    "the\u{301}",
    "\u{301}the",
    "the\u{200d}x",
    "the\u{200c}",
    "_the_",
    "'the'",
    "the's",
    "\u{130}nto",
    "\u{131}n",
    "\u{1e9e}",
    "stra\u{df}e",
    "\u{fb01}re",
    "\u{212a}",
    "\u{17f}",
    "\u{17f}UCH",
    "\u{3a3}\u{3a3}",
    "\u{3c3}\u{3a3}a",
    "\u{216b}the",
    "\u{217b}",
    "\u{bd}",
    "\u{2460}a\u{2460}",
    "\u{663}the\u{664}",
    "\u{ff11}\u{ff41}",
    "\u{1d7ce}x",
    "\u{85}",
    "\u{1680}",
    "\u{3000}",
    "\u{feff}",
    "\u{180e}",
    "\u{2028}\u{2029}",
    "\t\r\n\u{b}\u{c}",
    "...",
    "--",
    "!?#$%&*()",
    "\u{1f600}\u{1f3fd}",
    "\u{e000}",
    "\u{10ffff}",
    "\u{d7ff}\u{f900}",
    "\u{e01}\u{e31}\u{e49}",
    "\u{915}\u{94d}\u{937}",
    "\u{5d0}\u{5b8}",
    "ab\u{345}c",
    "IPv6",
    "x86_64",
];

/// A random character: any scalar value, letters and digits of many scripts among them.
fn any_char(random: &mut fastrand::Rng) -> char {
    loop {
        let c = match random.u8(..4) {
            0 => random.u32(..=0x10_ffff),
            1 => random.u32(..0x3000),
            _ => random.u32(0x20..0x250),
        };
        if let Some(c) = char::from_u32(c) {
            return c;
        }
    }
}

/// Random adversarial text of about `bytes`: pieces, stopwords, words of the seed, random
/// characters and separators.
fn adversarial(random: &mut fastrand::Rng, bytes: usize) -> String {
    let mut out = String::new();
    while out.len() < bytes {
        match random.u8(..6) {
            0 => out.push_str(ADVERSARIAL[random.usize(..ADVERSARIAL.len())]),
            1 => {
                let word = STOPWORDS[random.usize(..STOPWORDS.len())];
                for c in word.chars() {
                    if random.bool() {
                        out.extend(c.to_uppercase());
                    } else {
                        out.push(c);
                    }
                }
            }
            2 => out.push_str(TOKENS[random.usize(..TOKENS.len())]),
            3 => {
                for _ in 0..random.usize(1..6) {
                    out.push(any_char(random));
                }
            }
            4 => out.push_str(LETTERS_AND_DIGITS[random.usize(..LETTERS_AND_DIGITS.len())]),
            _ => out.push_str([" ", "", "", "-", "\u{a0}", "\n", "1", "\u{b2}"][random.usize(..8)]),
        }
    }
    out
}

/// The index's analyzer makes SurrealDB's terms of adversarial text too (the audit of #456):
/// 2,000 short random texts, words around tantivy's term limit in characters of one to four
/// bytes, and texts of 1.5 and 4 MiB; SurrealDB's terms cut as the index cuts them.
#[test]
fn the_index_s_analyzer_makes_surrealdb_s_terms_of_adversarial_text() {
    run(|| async {
        let db = functions().await;
        let analyze = |text: String| {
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
        let mut random = fastrand::Rng::with_seed(0x456);
        let mut texts: Vec<String> = ADVERSARIAL.iter().map(|&t| t.to_owned()).collect();
        for _ in 0..2000 {
            let bytes = random.usize(1..200);
            texts.push(adversarial(&mut random, bytes));
        }
        let max = muster_search::MAX_TERM_BYTES;
        for letter in ["z", "\u{e9}", "\u{4e2d}", "\u{1d400}"] {
            let each = letter.len();
            for chars in [max / each - 1, max / each, max / each + 1, max / each + 2] {
                let word = letter.repeat(chars);
                texts.push(format!("the {word}1 {word} THE"));
            }
        }
        texts.push(adversarial(&mut random, LIMIT + LIMIT / 2));
        texts.push(adversarial(&mut random, 4 * LIMIT - 4096));
        for text in texts {
            let want = cut(analyze(text.clone()).await);
            let got = muster_search::terms(&text);
            if got != want {
                let at = got.iter().zip(&want).position(|(a, b)| a != b);
                panic!(
                    "{} bytes, {} terms against {}, first difference at {at:?}: {:?} / {:?}; {:?}",
                    text.len(),
                    got.len(),
                    want.len(),
                    at.map(|i| &got[i]),
                    at.map(|i| &want[i]),
                    text.get(..200)
                );
            }
        }
    });
}

/// The cap counts characters, in SurrealDB and in the index alike: a word that ends at it is
/// read, one that starts past it isn't, and one the cut splits is read as far as the cut, with
/// characters of one, two, three and four bytes before the cut.
#[test]
fn text_past_the_cap_has_no_terms() {
    run(|| async {
        let db = functions().await;
        for pad in [".", "\u{2014}", "\u{1f600}"] {
            let filler = pad.repeat(muster_core::INDEXED_CHARS - 10);
            let text = format!("{filler} zebra outage relay");
            let mut reply = db
                .query("RETURN search::analyze('words', $text)")
                .bind(("text", text.clone()))
                .await
                .unwrap();
            let want: Vec<String> = reply.take(0).unwrap();
            // " zebra" takes six of the ten characters left, " out" the other four.
            assert_eq!(want, ["zebra", "out"], "{pad:?}");
            assert_eq!(muster_search::terms(&text), want, "{pad:?}");
        }
        let wide = "\u{e9}".repeat(muster_core::INDEXED_CHARS + 1);
        let mut reply = db
            .query("RETURN fn::search_words($text)")
            .bind(("text", wide.clone()))
            .await
            .unwrap();
        let read: Option<String> = reply.take(0).unwrap();
        assert_eq!(read.as_deref(), Some(muster_core::indexed_part(&wide)));
        assert_eq!(muster_search::search_words(&wide), read.unwrap());
    });
}
