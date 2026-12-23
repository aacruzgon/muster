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
/// `0010_search_long_text` redefines. `0011_background_change`, `0012_procedures`,
/// `0013_task_serves` and `0014_notice_detail` leave both alone.
fn current_analyzer() -> String {
    assert_eq!(
        MIGRATIONS.len(),
        14,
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

// ---------------------------------------------------------------------------------------------
// The audit of PR #431: what lies across every cut, against 0009's regexes over the whole text
// ---------------------------------------------------------------------------------------------

/// 0009's function without the limit: its two regexes, read from the migration, run over the
/// whole text by the `regex` crate, the engine SurrealDB 4.0.1 runs them with.
fn unlimited_regexes(text: &str) -> String {
    static REGEXES: std::sync::LazyLock<[regex::Regex; 2]> = std::sync::LazyLock::new(|| {
        let old = MIGRATIONS[8].text();
        let pattern = |from: &str| {
            let at = old.find(from).unwrap() + 1;
            let len = old[at..].find("/,").unwrap();
            regex::Regex::new(&old[at..at + len]).unwrap()
        };
        [pattern("/[^"), pattern("/(?i)")]
    });
    let [punctuation, stopwords] = &*REGEXES;
    let spaced = punctuation.replace_all(text, regex::NoExpand(" "));
    stopwords
        .replace_all(&spaced, regex::NoExpand(" "))
        .into_owned()
}

/// What the audit lays across the cuts between pieces, a cut at one of its characters: punctuation of one, three and four bytes, graphemes of several characters (a ZWJ
/// sequence, a flag, a letter and its combining mark, Hangul jamo), letters and digits of three
/// and four bytes, and stopwords beside `²`, `½`, `ſ` and combining marks.
const ACROSS: [&str; 24] = [
    "!!!???",
    "\u{2014}\u{2014}\u{2014}",
    "\u{1f600}\u{1f600}",
    "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}",
    "\u{1f1fa}\u{1f1f8}",
    "e\u{301}e\u{301}",
    "\u{1100}\u{1161}\u{11a8}",
    "\u{4e2d}\u{6587}\u{4e2d}",
    "\u{1d400}\u{1d401}\u{1d402}",
    "\u{1d7ce}\u{1d7cf}",
    " the ",
    " The\u{b2} ",
    "\u{b2}the\u{b2}",
    " \u{bd}a ",
    " \u{17f}uch ",
    " theme ",
    " x_the_y ",
    "isn't",
    " AND, ",
    "relay",
    " ",
    "  ",
    " a\u{301} ",
    "\u{a0}in\u{2028}",
];

/// A text of `bytes` bytes or a few more, at random from `seed`, with [`ACROSS`] on each cut
/// between 0010's pieces, at one of its characters at random (`at` counts the cuts over every
/// call).
/// `sparse` texts are mostly runs of punctuation, with some longer than a piece, so that 0009's
/// function reads them although they are over 1 MiB; the others are words with spaces.
fn across_cuts(seed: u64, bytes: usize, sparse: bool, at: &mut usize) -> String {
    const PUNCTUATION: [char; 6] = ['!', '.', '\u{2014}', '\u{1f600}', ' ', '\u{301}'];
    const PAD: [char; 5] = [' ', 'x', '!', '\u{2014}', '\u{b2}'];
    let mut random = fastrand::Rng::with_seed(seed);
    let mut out = String::new();
    let mut chars = 0;
    let mut cut = PIECE;
    while out.len() < bytes {
        while cut <= chars {
            cut += PIECE;
        }
        if chars + 64 >= cut {
            let pattern = ACROSS[*at % ACROSS.len()];
            let before = random.usize(..=pattern.chars().count());
            *at += 1;
            let pad = PAD[random.usize(..PAD.len())];
            while chars < cut - before {
                out.push(pad);
                chars += 1;
            }
            out.push_str(pattern);
            chars += pattern.chars().count();
            continue;
        }
        let token = TOKENS[random.usize(..TOKENS.len())];
        out.push_str(token);
        chars += token.chars().count();
        if sparse {
            let (run, ch) = if random.u16(..400) == 0 {
                (random.usize(PIECE..3 * PIECE), '.')
            } else {
                (
                    random.usize(20..80),
                    PUNCTUATION[random.usize(..PUNCTUATION.len())],
                )
            };
            for _ in 0..run {
                out.push(ch);
            }
            chars += run;
        } else {
            let sep = match random.u8(..10) {
                0 => "",
                1 => ", ",
                _ => " ",
            };
            out.push_str(sep);
            chars += sep.chars().count();
        }
    }
    out
}

/// The audit's check of 0010's claim, byte for byte: a text 0009's function read, over 1 MiB or
/// not, 0010's reads as 0009's did; a longer one as 0009's regexes read it over the whole text,
/// with a stopword, a run of punctuation, a grapheme or a character of up to four bytes across
/// every cut; up to 4 MiB, of characters of four bytes too; and at the edge of 1 MiB, where
/// 0009's limit falls.
#[test]
fn every_cut_reads_as_0009s_regexes_read_the_whole_text() {
    run(|| async {
        let db = functions().await;
        let at = &mut 0;
        // Over 1 MiB, mostly punctuation: 0009's function read them.
        for (seed, bytes) in [(21, LIMIT + 1), (22, 2 * LIMIT), (23, 4 * LIMIT - 1)] {
            let text = across_cuts(seed, bytes, true, at);
            assert!(text.len() > LIMIT);
            let old = call(&db, "words_0009", &text).await.unwrap();
            assert!(old == unlimited_regexes(&text), "seed {seed}");
            assert!(
                call(&db, "search_words", &text).await.unwrap() == old,
                "seed {seed}"
            );
        }
        // Words and spaces, which 0009's function refused over 1 MiB.
        for (seed, bytes) in [
            (31, 600_000),
            (32, LIMIT + 1),
            (33, 2 * LIMIT + 7),
            (34, 3 * LIMIT),
            (35, 4 * LIMIT - 1),
            (36, 4 * LIMIT - 1),
        ] {
            let text = across_cuts(seed, bytes, false, at);
            assert!(
                call(&db, "search_words", &text).await.unwrap() == unlimited_regexes(&text),
                "seed {seed}, {} bytes",
                text.len()
            );
        }
        assert!(*at > 3 * ACROSS.len(), "{at} cuts");
        // 4 MiB of characters of four bytes: letters and spaces, letters alone (the stretches
        // two pieces of 512 KiB, which is the limit itself), and symbols alone.
        let mut letters = "\u{1d400}\u{1d401}\u{1d402} ".repeat(4 * LIMIT / 13);
        letters.push_str("\u{1d400}\u{1d401}");
        let solid = "\u{1d400}".repeat(LIMIT);
        let emoji = "\u{1f600}".repeat(LIMIT);
        for text in [&letters, &solid, &emoji] {
            assert!(text.len() > 4 * LIMIT - 13, "{}", text.len());
            assert!(
                call(&db, "search_words", text).await.unwrap() == unlimited_regexes(text),
                "{:?}",
                text.get(..8)
            );
        }
        // 4 MiB less a byte of one letter: thirty-two pieces with no space.
        let a = "a".repeat(4 * LIMIT - 1);
        assert!(
            call(&db, "search_words", &a).await.unwrap() == a,
            "no space"
        );
        // At the limit: punctuation leaving exactly 1 MiB, which 0009's read, and a byte more,
        // which it refused.
        let words = "relay the in a outage ".repeat(LIMIT / 22 + 1);
        for spaced in [LIMIT, LIMIT + 1] {
            let text = format!("{}{}", &words[..spaced - 1], "\u{2014}".repeat(100_000));
            assert!(text.len() > LIMIT && !text[..spaced - 1].ends_with(' '));
            let new = call(&db, "search_words", &text).await.unwrap();
            assert!(new == unlimited_regexes(&text), "{spaced}");
            let old = call(&db, "words_0009", &text).await;
            if spaced == LIMIT {
                assert!(old.unwrap() == new, "0009 at {spaced}");
            } else {
                assert!(
                    old.unwrap_err()
                        .contains("Output must not exceed 1048576 bytes")
                );
            }
        }
    });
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
/// of the audit's inputs, of letters next to digits, and of random text up to 4 MiB: so the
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
        let word = "z".repeat(muster_search::MAX_TERM_BYTES + 10);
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
