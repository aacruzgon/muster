//! The fixed query set: for each corpus, 67 queries in each of nine cells, 1, 2 or 3 words by
//! rare, mixed or common words, so each class (each word count, each frequency) has 201. Every
//! query is run within one project and across all.
//!
//! A query's words are drawn from one task (seeded), so every query has at least one hit,
//! within that task's project and across all, as a person searching for a task they remember
//! would. The frequency bands are by document frequency, the share of all tasks a word's term
//! is in, anywhere in the task:
//!
//! - rare: 0.02 % to 0.5 % (100 to 2,500 tasks);
//! - medium: 1 % to 10 %;
//! - common: 25 % or more; the commonest term (nearly every task) is one of the words in a
//!   third of the common queries.
//!
//! The cells: rare is every word rare; common is every word common; mixed is one medium word
//! (1 word), a rare and a common one (2), or a rare, a medium and a common one (3).
//!
//! Queries are distinct, except in a cell that has too few: the synthetic corpus has about 40
//! words in a quarter of the tasks or more, so its one-common-word cell repeats some.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::corpus::{self, Doc};
use crate::text::{Analyzer, searchable};

pub const PER_CELL: usize = 67;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Query {
    pub id: usize,
    /// 1, 2 or 3.
    pub words: usize,
    /// `rare`, `mixed` or `common`.
    pub freq: String,
    pub text: String,
    /// The project of the task the words came from: the scope of the within-project run.
    pub project: String,
    /// Each word's document frequency, as a share of all tasks.
    pub df: Vec<f64>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Band {
    Rare,
    Medium,
    Common,
}

/// Each task's distinct terms with a surface word for each.
fn task_terms(an: &Analyzer, d: &Doc) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut terms = Vec::new();
    for text in [&d.title, &d.body].into_iter().chain(d.notes.iter()) {
        for word in text.split(|c: char| !c.is_alphanumeric()) {
            if word.is_empty() {
                continue;
            }
            terms.clear();
            an.terms(word, &mut terms);
            // A plain word of letters only, so it is one term and one query word.
            if terms.len() == 1 && searchable(&terms[0]) && word.chars().all(char::is_alphabetic) {
                out.entry(terms[0].clone()).or_insert_with(|| word.to_lowercase());
            }
        }
    }
    out
}

pub fn generate(name: &str) -> Result<()> {
    let docs = corpus::read(name)?;
    let an = Analyzer::default();
    // Document frequency of every term (any field), with every term a task holds.
    let mut df: HashMap<String, u32> = HashMap::new();
    for d in &docs {
        let mut terms = Vec::new();
        for text in [&d.title, &d.body].into_iter().chain(d.notes.iter()) {
            an.terms(text, &mut terms);
        }
        let distinct: BTreeSet<String> = terms.into_iter().collect();
        for t in &distinct {
            *df.entry(t.clone()).or_default() += 1;
        }
    }
    #[expect(clippy::cast_precision_loss)]
    let n = docs.len() as f64;
    let share = |t: &str| f64::from(df.get(t).copied().unwrap_or(0)) / n;
    let top = df
        .iter()
        .filter(|(t, _)| searchable(t))
        .max_by_key(|(_, c)| **c)
        .map(|(t, _)| t.clone())
        .unwrap();
    eprintln!("commonest term: {top} in {:.2} % of tasks", share(&top) * 100.0);
    let band = |t: &str| {
        let s = share(t);
        if (0.0002..=0.005).contains(&s) {
            Some(Band::Rare)
        } else if (0.01..=0.10).contains(&s) {
            Some(Band::Medium)
        } else if s >= 0.25 {
            Some(Band::Common)
        } else {
            None
        }
    };
    let cells: [(usize, &str, &[Band]); 9] = [
        (1, "rare", &[Band::Rare]),
        (1, "mixed", &[Band::Medium]),
        (1, "common", &[Band::Common]),
        (2, "rare", &[Band::Rare, Band::Rare]),
        (2, "mixed", &[Band::Rare, Band::Common]),
        (2, "common", &[Band::Common, Band::Common]),
        (3, "rare", &[Band::Rare, Band::Rare, Band::Rare]),
        (3, "mixed", &[Band::Rare, Band::Medium, Band::Common]),
        (3, "common", &[Band::Common, Band::Common, Band::Common]),
    ];
    let mut rng = fastrand::Rng::with_seed(0x57_0003);
    let mut queries = Vec::new();
    for (words, freq, bands) in cells {
        let mut made = 0;
        let mut seen = BTreeSet::new();
        // A cell with few distinct queries (one common word: the corpus has few common words)
        // repeats some once it has tried this many times in a row for a new one.
        let mut misses = 0;
        while made < PER_CELL {
            let d = &docs[rng.usize(..docs.len())];
            let terms = task_terms(&an, d);
            let mut by_band: BTreeMap<Band, Vec<(&String, &String)>> = BTreeMap::new();
            for (t, w) in &terms {
                if let Some(b) = band(t) {
                    by_band.entry(b).or_default().push((t, w));
                }
            }
            let mut chosen: Vec<(String, String)> = Vec::new();
            let mut ok = true;
            for (i, b) in bands.iter().enumerate() {
                // A third of the common queries carry the commonest term.
                if *b == Band::Common && i == 0 && made % 3 == 0 && terms.contains_key(&top) {
                    chosen.push((top.clone(), terms[&top].clone()));
                    continue;
                }
                let pool: Vec<_> = by_band
                    .get(b)
                    .map(|v| v.iter().filter(|(t, _)| !chosen.iter().any(|(c, _)| c == *t)).collect())
                    .unwrap_or_default();
                if pool.is_empty() {
                    ok = false;
                    break;
                }
                let (t, w) = pool[rng.usize(..pool.len())];
                chosen.push(((*t).clone(), (*w).clone()));
            }
            if !ok {
                continue;
            }
            let text = chosen.iter().map(|(_, w)| w.as_str()).collect::<Vec<_>>().join(" ");
            if !seen.insert(text.clone()) && misses < 2000 {
                misses += 1;
                continue;
            }
            misses = 0;
            queries.push(Query {
                id: queries.len(),
                words,
                freq: freq.to_owned(),
                text,
                project: d.p.clone(),
                df: chosen.iter().map(|(t, _)| share(t)).collect(),
            });
            made += 1;
        }
    }
    let path = crate::env::results_dir().join(format!("{name}-queries.json"));
    std::fs::create_dir_all(crate::env::results_dir())?;
    std::fs::write(&path, serde_json::to_string_pretty(&queries)?)?;
    eprintln!("{} queries written to {}", queries.len(), path.display());
    Ok(())
}

pub fn read(name: &str) -> Result<Vec<Query>> {
    let path = crate::env::results_dir().join(format!("{name}-queries.json"));
    Ok(serde_json::from_str(&std::fs::read_to_string(path)?)?)
}
