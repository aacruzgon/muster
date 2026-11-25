//! The two corpora at N4's scale: 50 projects of 10,000 tasks, about 2 notes a task, skewed.
//!
//! - **Synthetic** (`syn`): words from a Zipf-like vocabulary of 30,000 made-up words, so the
//!   commonest word is in nearly every task. The words are consonant-vowel syllables with no
//!   `e`, `i` or `y`, which the English stemmer leaves alone, so each word is its own term.
//! - **Realistic** (`real`): GitHub issues and pull requests (titles, bodies) with their
//!   comments as notes, fetched by `fetch_issues.py`, sampled with replacement to 500,000 tasks
//!   with light perturbation (sentences shuffled, one sometimes dropped, comments subsampled
//!   and shuffled).
//!
//! Each is written once to `$S7_DATA/<name>.jsonl`, one task a line, and read back by every
//! later step, so loads, queries and judgments all see the same text.

use std::collections::BTreeMap;
use std::io::{BufRead, BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const PROJECTS: u32 = 50;
pub const PER_PROJECT: u32 = 10_000;

/// One task: its project key and number, title, body and notes' bodies.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Doc {
    pub p: String,
    pub n: u32,
    pub title: String,
    pub body: String,
    pub notes: Vec<String>,
}

pub fn project_key(i: u32) -> String {
    format!("p{i}")
}

/// The term that stands for project `key` in the combined field (approach A's within-project
/// variant): letters only, so the `class` tokenizer keeps it whole, and ending in `q`, which
/// the English stemmer leaves alone. Checked against `search::analyze` at setup.
pub fn project_token(key: &str) -> String {
    let mut t = String::from("zqk");
    for b in key.bytes() {
        t.push(char::from(b'a' + (b >> 4)));
        t.push(char::from(b'a' + (b & 15)));
    }
    t.push('q');
    t
}

pub fn path(name: &str) -> PathBuf {
    crate::env::data_dir().join(format!("{name}.jsonl"))
}

pub fn read(name: &str) -> Result<Vec<Doc>> {
    let file = std::fs::File::open(path(name)).with_context(|| format!("corpus {name}"))?;
    let mut docs = Vec::new();
    for line in std::io::BufReader::new(file).lines() {
        docs.push(serde_json::from_str(&line?)?);
    }
    Ok(docs)
}

fn write(name: &str, docs: &[Doc]) -> Result<()> {
    let mut out = BufWriter::new(std::fs::File::create(path(name))?);
    for d in docs {
        serde_json::to_writer(&mut out, d)?;
        out.write_all(b"\n")?;
    }
    out.flush()?;
    Ok(())
}

/// How many notes a task gets: exponential with mean 2.5, floored (mean about 2), at most 50;
/// one task in 997 has exactly 50, so the write test finds them.
fn note_count(rng: &mut fastrand::Rng, n: u32) -> usize {
    if n % 997 == 0 {
        return 50;
    }
    let e = -(1.0 - rng.f64()).ln() * 2.5;
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let k = e.floor() as usize;
    k.min(50)
}

// ---------------------------------------------------------------------------------------------
// Synthetic
// ---------------------------------------------------------------------------------------------

pub const VOCABULARY: usize = 30_000;

/// Word `i` of the synthetic vocabulary: three consonant-vowel syllables.
pub fn syn_word(i: usize) -> String {
    const C: &[u8] = b"bdfgklmnprstvz";
    const V: &[u8] = b"aou";
    let s = C.len() * V.len();
    let mut w = String::new();
    let mut x = i;
    for _ in 0..3 {
        let syl = x % s;
        x /= s;
        w.push(char::from(C[syl / V.len()]));
        w.push(char::from(V[syl % V.len()]));
    }
    w
}

struct Zipf {
    cumulative: Vec<f64>,
}

impl Zipf {
    fn new(n: usize, s: f64) -> Self {
        let mut total = 0.0;
        let mut cumulative = Vec::with_capacity(n);
        for r in 0..n {
            #[expect(clippy::cast_precision_loss)]
            let w = 1.0 / ((r + 1) as f64).powf(s);
            total += w;
            cumulative.push(total);
        }
        for c in &mut cumulative {
            *c /= total;
        }
        Self { cumulative }
    }

    fn sample(&self, rng: &mut fastrand::Rng) -> usize {
        let u = rng.f64();
        self.cumulative.partition_point(|c| *c < u).min(self.cumulative.len() - 1)
    }
}

pub fn synthetic() -> Result<()> {
    let vocab: Vec<String> = (0..VOCABULARY).map(syn_word).collect();
    let zipf = Zipf::new(VOCABULARY, 1.0);
    let mut rng = fastrand::Rng::with_seed(0x57_0001);
    let mut words = |rng: &mut fastrand::Rng, lo: usize, hi: usize| {
        let k = rng.usize(lo..=hi);
        (0..k)
            .map(|_| vocab[zipf.sample(rng)].as_str())
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut docs = Vec::new();
    for p in 0..PROJECTS {
        for n in 1..=PER_PROJECT {
            let title = words(&mut rng, 3, 9);
            let body = words(&mut rng, 15, 120);
            let notes = (0..note_count(&mut rng, n))
                .map(|_| words(&mut rng, 5, 50))
                .collect();
            docs.push(Doc {
                p: project_key(p),
                n,
                title,
                body,
                notes,
            });
        }
    }
    write("syn", &docs)
}

// ---------------------------------------------------------------------------------------------
// Realistic
// ---------------------------------------------------------------------------------------------

const TITLE_MAX: usize = 200;
const BODY_MAX: usize = 2000;
const NOTE_MAX: usize = 1000;

#[derive(Deserialize)]
struct Page<T> {
    rows: Vec<T>,
}

#[derive(Deserialize)]
struct IssueRow {
    n: u32,
    title: String,
    body: String,
}

#[derive(Deserialize)]
struct CommentRow {
    n: u32,
    body: String,
}

struct Issue {
    title: String,
    body: String,
    comments: Vec<String>,
}

fn pages<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Vec<T>> {
    let mut rows = Vec::new();
    if !path.exists() {
        return Ok(rows);
    }
    for line in std::io::BufReader::new(std::fs::File::open(path)?).lines() {
        let page: Page<T> = serde_json::from_str(&line?)?;
        rows.extend(page.rows);
    }
    Ok(rows)
}

/// Markdown left as it is, but HTML comments (issue templates) dropped, control characters
/// turned to spaces, and the text cut at a word boundary below `max` bytes.
fn clean(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        rest = rest[start..].find("-->").map_or("", |end| &rest[start + end + 3..]);
    }
    out.push_str(rest);
    let out: String = out
        .chars()
        .map(|c| if c.is_control() && c != '\n' { ' ' } else { c })
        .collect();
    cut(out.trim(), max)
}

fn cut(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let head = &text[..end];
    head.rfind(char::is_whitespace)
        .map_or(head, |at| &head[..at])
        .to_owned()
}

/// The body's sentences, at line breaks and sentence ends.
fn sentences(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in body.split('\n') {
        let mut start = 0;
        let bytes = line.as_bytes();
        for i in 0..bytes.len() {
            if matches!(bytes[i], b'.' | b'?' | b'!') && bytes.get(i + 1) == Some(&b' ') {
                out.push(line[start..=i].trim().to_owned());
                start = i + 1;
            }
        }
        let tail = line[start..].trim();
        if !tail.is_empty() {
            out.push(tail.to_owned());
        }
    }
    out.retain(|s| !s.is_empty());
    out
}

pub fn realistic(gh: &Path) -> Result<()> {
    let mut issues: Vec<Issue> = Vec::new();
    let mut names: Vec<String> = std::fs::read_dir(gh)?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.ends_with(".issues.jsonl"))
        .collect();
    names.sort();
    for name in &names {
        let repo = name.trim_end_matches(".issues.jsonl");
        let mut comments: BTreeMap<u32, Vec<String>> = BTreeMap::new();
        for c in pages::<CommentRow>(&gh.join(format!("{repo}.comments.jsonl")))? {
            let body = clean(&c.body, NOTE_MAX);
            if !body.is_empty() {
                comments.entry(c.n).or_default().push(body);
            }
        }
        let rows = pages::<IssueRow>(&gh.join(name))?;
        eprintln!("{repo}: {} issues, {} with comments", rows.len(), comments.len());
        for i in rows {
            let title = cut(i.title.trim(), TITLE_MAX);
            if title.is_empty() {
                continue;
            }
            issues.push(Issue {
                title,
                body: clean(&i.body, BODY_MAX),
                comments: comments.remove(&i.n).unwrap_or_default(),
            });
        }
    }
    anyhow::ensure!(!issues.is_empty(), "no issues under {}", gh.display());
    #[expect(clippy::cast_precision_loss)]
    let mean = issues.iter().map(|i| i.comments.len()).sum::<usize>() as f64 / issues.len() as f64;
    // Keep each comment with this probability, so a task has about 2 notes.
    let keep = (2.0 / mean).min(1.0);
    eprintln!(
        "{} issues, {mean:.2} comments each; keeping a comment with p = {keep:.2}",
        issues.len()
    );
    let mut rng = fastrand::Rng::with_seed(0x57_0002);
    let mut docs = Vec::new();
    for p in 0..PROJECTS {
        for n in 1..=PER_PROJECT {
            let issue = &issues[rng.usize(..issues.len())];
            let mut parts = sentences(&issue.body);
            rng.shuffle(&mut parts);
            if parts.len() > 3 && rng.f64() < 0.3 {
                parts.pop();
            }
            let mut notes: Vec<String> = issue
                .comments
                .iter()
                .filter(|_| rng.f64() < keep)
                .take(50)
                .cloned()
                .collect();
            rng.shuffle(&mut notes);
            docs.push(Doc {
                p: project_key(p),
                n,
                title: issue.title.clone(),
                body: parts.join(" "),
                notes,
            });
        }
    }
    write("real", &docs)
}
