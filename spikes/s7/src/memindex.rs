//! Approach R: an in-memory inverted index in the process, as musterd could keep one fed from
//! the change feed, scoring by SurrealDB 4.0.1's own BM25 (`surrealdb-idx`'s
//! `kernels::fulltext::Bm25`: the smoothed idf `ln(1 + (N − n + 0.5)/(n + 0.5))`, `tf′ = 1 +
//! ln tf`, `k1 = 1.2` as an `f32`, `b = 0.75`), per field, with today's exact rule: every word
//! in some field, the sum of each word's title, body and best-note scores, then the id.
//!
//! It is built from the corpus file, not from the change feed: the build cost and the memory
//! are what the spike measures; feeding it is a design question (docs/spikes/s7-search.md).

use std::collections::HashMap;
use std::time::Instant;

use crate::corpus::Doc;
use crate::search::{Id, sort_hits};
use crate::text::Analyzer;

const K1: f32 = 1.2;
const B: f32 = 0.75;

#[derive(Default)]
struct Field {
    /// Per term: the documents (ascending) and the term's frequency in each.
    docs: Vec<Vec<u32>>,
    tfs: Vec<Vec<u16>>,
    lens: Vec<u32>,
    total: u128,
}

impl Field {
    fn add(&mut self, doc: u32, terms: &[u32], scratch: &mut HashMap<u32, u16>) {
        scratch.clear();
        for t in terms {
            *scratch.entry(*t).or_default() += 1;
        }
        for (t, tf) in scratch.iter() {
            let t = *t as usize;
            if self.docs.len() <= t {
                self.docs.resize_with(t + 1, Vec::new);
                self.tfs.resize_with(t + 1, Vec::new);
            }
            self.docs[t].push(doc);
            self.tfs[t].push(*tf);
        }
        self.lens.push(u32::try_from(terms.len()).unwrap());
        self.total += terms.len() as u128;
    }

    fn sort(&mut self) {
        for (d, f) in self.docs.iter_mut().zip(self.tfs.iter_mut()) {
            let mut pairs: Vec<(u32, u16)> = d.iter().copied().zip(f.iter().copied()).collect();
            pairs.sort_unstable();
            *d = pairs.iter().map(|p| p.0).collect();
            *f = pairs.iter().map(|p| p.1).collect();
        }
    }

    fn bm25(&self) -> (f64, f64, f64, f64) {
        #[expect(clippy::cast_precision_loss)]
        let n = self.lens.len() as f64;
        let k1 = f64::from(K1);
        let b = f64::from(B);
        #[expect(clippy::cast_precision_loss)]
        let b_over_avg = if n > 0.0 && self.total > 0 { b / ((self.total as f64) / n) } else { 0.0 };
        (k1, 1.0 - b, b_over_avg, n)
    }

    /// Every (doc, score) of term `t`, with `doc` in `range`.
    fn scores(&self, t: Option<u32>, range: (u32, u32), mut f: impl FnMut(u32, f64)) {
        let Some(t) = t else { return };
        let Some(docs) = self.docs.get(t as usize) else { return };
        let tfs = &self.tfs[t as usize];
        let (k1, one_minus_b, b_over_avg, n) = self.bm25();
        #[expect(clippy::cast_precision_loss)]
        let df = (docs.len() as f64).min(n);
        let idf = ((n - df + 0.5) / (df + 0.5)).ln_1p();
        let lo = docs.partition_point(|d| *d < range.0);
        let hi = docs.partition_point(|d| *d < range.1);
        for i in lo..hi {
            let tf_prime = 1.0 + f64::from(tfs[i]).ln();
            let dl = f64::from(self.lens[docs[i] as usize]);
            let norm = one_minus_b + b_over_avg * dl;
            f(docs[i], idf * (k1 + 1.0) * tf_prime / (tf_prime + k1 * norm));
        }
    }

    fn bytes(&self) -> usize {
        self.docs.iter().map(|d| d.capacity() * 4 + 24).sum::<usize>()
            + self.tfs.iter().map(|d| d.capacity() * 2 + 24).sum::<usize>()
            + self.lens.capacity() * 4
    }
}

pub struct MemIndex {
    terms: HashMap<String, u32>,
    ids: Vec<Id>,
    title: Field,
    body: Field,
    notes: Field,
    /// Each note's task.
    note_task: Vec<u32>,
    /// Each project's range of tasks.
    projects: HashMap<String, (u32, u32)>,
    pub build_secs: f64,
}

impl MemIndex {
    pub fn build(docs: &[Doc]) -> Self {
        let started = Instant::now();
        let an = Analyzer::default();
        let mut idx = Self {
            terms: HashMap::new(),
            ids: Vec::new(),
            title: Field::default(),
            body: Field::default(),
            notes: Field::default(),
            note_task: Vec::new(),
            projects: HashMap::new(),
            build_secs: 0.0,
        };
        let mut words = Vec::new();
        let mut ids = Vec::new();
        let mut scratch = HashMap::new();
        let mut note = 0;
        for (i, d) in docs.iter().enumerate() {
            let doc = u32::try_from(i).unwrap();
            idx.ids.push((d.p.clone(), d.n));
            let r = idx.projects.entry(d.p.clone()).or_insert((doc, doc));
            r.1 = doc + 1;
            let mut intern = |text: &str, idx: &mut Self| {
                words.clear();
                an.terms(text, &mut words);
                ids.clear();
                for w in &words {
                    let next = u32::try_from(idx.terms.len()).unwrap();
                    ids.push(*idx.terms.entry(w.clone()).or_insert(next));
                }
                ids.clone()
            };
            let t = intern(&d.title, &mut idx);
            idx.title.add(doc, &t, &mut scratch);
            let b = intern(&d.body, &mut idx);
            idx.body.add(doc, &b, &mut scratch);
            for n in &d.notes {
                let t = intern(n, &mut idx);
                idx.notes.add(note, &t, &mut scratch);
                idx.note_task.push(doc);
                note += 1;
            }
        }
        idx.title.sort();
        idx.body.sort();
        idx.notes.sort();
        idx.build_secs = started.elapsed().as_secs_f64();
        idx
    }

    /// The index's own memory, roughly: postings, lengths, ids and the term dictionary.
    pub fn bytes(&self) -> usize {
        self.title.bytes()
            + self.body.bytes()
            + self.notes.bytes()
            + self.note_task.capacity() * 4
            + self.ids.iter().map(|(p, _)| p.capacity() + 32).sum::<usize>()
            + self.terms.keys().map(|k| k.capacity() + 40).sum::<usize>()
    }

    /// Today's exact top `k` for `words` (each one term), in `project` or across all.
    pub fn search(&self, an: &Analyzer, words: &[String], project: Option<&str>, k: usize) -> Vec<(Id, f64)> {
        let n = self.ids.len();
        let range = match project {
            Some(p) => self.projects.get(p).copied().unwrap_or((0, 0)),
            None => (0, u32::try_from(n).unwrap()),
        };
        let base = range.0 as usize;
        let width = (range.1 - range.0) as usize;
        let mut sum = vec![0.0f64; width];
        let mut count = vec![0u8; width];
        let mut t = vec![f64::NAN; width];
        let mut b = vec![f64::NAN; width];
        let mut nb = vec![f64::NAN; width];
        let mut touched: Vec<u32> = Vec::new();
        for (wi, w) in words.iter().enumerate() {
            let term = self.terms.get(&an.stem(w)).copied();
            touched.clear();
            self.title.scores(term, range, |d, s| {
                let i = d as usize - base;
                if t[i].is_nan() && b[i].is_nan() && nb[i].is_nan() {
                    touched.push(d);
                }
                t[i] = s;
            });
            self.body.scores(term, range, |d, s| {
                let i = d as usize - base;
                if t[i].is_nan() && b[i].is_nan() && nb[i].is_nan() {
                    touched.push(d);
                }
                b[i] = s;
            });
            let (lo, hi) = (range.0, range.1);
            self.notes.scores(term, (0, u32::MAX), |nd, s| {
                let d = self.note_task[nd as usize];
                if d < lo || d >= hi {
                    return;
                }
                let i = d as usize - base;
                if t[i].is_nan() && b[i].is_nan() && nb[i].is_nan() {
                    touched.push(d);
                }
                nb[i] = if nb[i].is_nan() { s } else { nb[i].max(s) };
            });
            let want = u8::try_from(wi).unwrap();
            for &d in &touched {
                let i = d as usize - base;
                if count[i] == want {
                    for s in [t[i], b[i], nb[i]] {
                        if !s.is_nan() {
                            sum[i] += s;
                        }
                    }
                    count[i] += 1;
                }
                t[i] = f64::NAN;
                b[i] = f64::NAN;
                nb[i] = f64::NAN;
            }
        }
        let all = u8::try_from(words.len()).unwrap();
        let mut found: Vec<(Id, f64)> = (0..width)
            .filter(|i| count[*i] == all)
            .map(|i| (self.ids[base + i].clone(), sum[i]))
            .collect();
        sort_hits(&mut found);
        found.truncate(k);
        found
    }
}
