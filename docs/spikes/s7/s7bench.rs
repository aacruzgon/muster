//! s7bench: the S7 spike's prototype of a full-text index kept by musterd (tantivy), measured
//! on the same text as the scratch SurrealDB copies (export.py's JSON lines).
//!
//!   s7bench build DIR TEXT.jsonl HEAP_MB
//!   s7bench query DIR [--project P] [--limit N] [--reps R] [--threads T] QUERY...
//!   s7bench write DIR --n N --batch B
//!   s7bench ids DIR QUERY        every task the query matches, an id a line (setcmp.py)
//!   s7bench analyze              JSON strings on stdin, each one's terms as JSON (ancmp.py)
//!
//! One document per task: `id` ("lt01/57", for updates), `project`, `title`, `body` and `notes`
//! (every note's body, a value each). The analyzer is Muster's `words` as near as tantivy has it:
//! split at anything not a letter or digit, lowercase, Muster's 33 stopwords, English snowball.
//! A query matches a task when every word matches in some field (all of a word's terms in one
//! field), and is scored by the sum of the matching fields' BM25, as Muster's search ranks.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader};
use std::time::Instant;

use tantivy::collector::{Count, TopDocs};
use tantivy::query::{BooleanQuery, ConstScoreQuery, Occur, Query, TermQuery};
use tantivy::schema::{
    Field, IndexRecordOption, Schema, TextFieldIndexing, TextOptions, Value, INDEXED, STORED,
    STRING,
};
use tantivy::tokenizer::{
    Language, LowerCaser, SimpleTokenizer, Stemmer, StopWordFilter, TextAnalyzer, TokenStream,
};
use tantivy::{Index, IndexReader, IndexWriter, ReloadPolicy, TantivyDocument, Term};

const STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "but", "by", "for", "if", "in", "into", "is", "it",
    "no", "not", "of", "on", "or", "such", "that", "the", "their", "then", "there", "these",
    "they", "this", "to", "was", "will", "with",
];

fn analyzer() -> TextAnalyzer {
    TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(LowerCaser)
        .filter(StopWordFilter::remove(STOPWORDS.iter().map(|w| w.to_string())))
        .filter(Stemmer::new(Language::English))
        .build()
}

struct Fields {
    id: Field,
    project: Field,
    title: Field,
    body: Field,
    notes: Field,
}

fn schema() -> (Schema, Fields) {
    let mut b = Schema::builder();
    let text = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer("muster")
            .set_index_option(IndexRecordOption::WithFreqs),
    );
    let id = b.add_text_field("id", STRING | STORED);
    let project = b.add_text_field("project", STRING);
    let title = b.add_text_field("title", text.clone());
    let body = b.add_text_field("body", text.clone());
    let notes = b.add_text_field("notes", text);
    let _ = INDEXED;
    (b.build(), Fields { id, project, title, body, notes })
}

fn open(dir: &str) -> (Index, Fields) {
    let (_, f) = schema();
    let index = Index::open_in_dir(dir).expect("open index");
    index.tokenizers().register("muster", analyzer());
    (index, f)
}

fn mem() -> String {
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    s.lines()
        .filter(|l| l.starts_with("VmRSS") || l.starts_with("VmHWM") || l.starts_with("RssAnon") || l.starts_with("RssFile"))
        .map(|l| l.split_whitespace().take(2).collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join(" ")
}

fn dir_size(dir: &str) -> u64 {
    std::fs::read_dir(dir)
        .map(|d| d.filter_map(|e| e.ok()?.metadata().ok()).map(|m| m.len()).sum())
        .unwrap_or(0)
}

struct Task {
    title: String,
    body: String,
    notes: Vec<String>,
}

fn doc(f: &Fields, project: &str, number: u64, t: &Task) -> TantivyDocument {
    let mut d = TantivyDocument::default();
    d.add_text(f.id, format!("{project}/{number}"));
    d.add_text(f.project, project);
    d.add_text(f.title, &t.title);
    d.add_text(f.body, &t.body);
    for n in &t.notes {
        d.add_text(f.notes, n);
    }
    d
}

fn build(dir: &str, text: &str, heap_mb: usize) {
    std::fs::create_dir_all(dir).unwrap();
    let (schema, f) = schema();
    let index = Index::create_in_dir(dir, schema).expect("create");
    index.tokenizers().register("muster", analyzer());
    let mut w: IndexWriter = index.writer_with_num_threads(1, heap_mb * 1_000_000).unwrap();
    let start = Instant::now();
    let mut project = String::new();
    let mut tasks: BTreeMap<u64, Task> = BTreeMap::new();
    let (mut ndocs, mut nnotes) = (0u64, 0u64);
    let mut flush = |w: &mut IndexWriter, project: &str, tasks: &mut BTreeMap<u64, Task>| {
        for (n, t) in std::mem::take(tasks) {
            w.add_document(doc(&f, project, n, &t)).unwrap();
            ndocs += 1;
        }
    };
    for line in BufReader::new(std::fs::File::open(text).unwrap()).lines() {
        let v: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
        if let Some(t) = v.get("t") {
            let p = t[0].as_str().unwrap();
            if p != project {
                flush(&mut w, &project, &mut tasks);
                project = p.to_string();
            }
            tasks.insert(t[1].as_u64().unwrap(), Task {
                title: t[2].as_str().unwrap_or("").into(),
                body: t[3].as_str().unwrap_or("").into(),
                notes: vec![],
            });
        } else if let Some(n) = v.get("n") {
            if let Some(t) = tasks.get_mut(&n[1].as_u64().unwrap()) {
                t.notes.push(n[2].as_str().unwrap_or("").into());
                nnotes += 1;
            }
        }
    }
    flush(&mut w, &project, &mut tasks);
    let added = start.elapsed();
    w.commit().unwrap();
    let committed = start.elapsed();
    w.wait_merging_threads().unwrap();
    let merged = start.elapsed();
    println!(
        "{{\"op\":\"build\",\"docs\":{ndocs},\"notes\":{nnotes},\"s_added\":{:.2},\"s_committed\":{:.2},\"s_merged\":{:.2},\"bytes\":{},\"mem\":\"{}\"}}",
        added.as_secs_f64(), committed.as_secs_f64(), merged.as_secs_f64(), dir_size(dir), mem()
    );
}

/// The query's words, each as its terms (sorted, so `Relays` after `relay` counts once).
fn words(q: &str) -> Vec<Vec<String>> {
    let mut a = analyzer();
    let mut seen = BTreeMap::new();
    for w in q.split_whitespace() {
        let mut terms = vec![];
        let mut s = a.token_stream(w);
        while s.advance() {
            terms.push(s.token().text.clone());
        }
        terms.sort();
        if !terms.is_empty() {
            seen.entry(terms.clone()).or_insert(terms);
        }
    }
    seen.into_values().collect()
}

fn build_query(f: &Fields, q: &str, project: Option<&str>) -> Box<dyn Query> {
    let mut must: Vec<(Occur, Box<dyn Query>)> = vec![];
    for terms in words(q) {
        let mut per_field: Vec<(Occur, Box<dyn Query>)> = vec![];
        for field in [f.title, f.body, f.notes] {
            let all: Vec<(Occur, Box<dyn Query>)> = terms
                .iter()
                .map(|t| {
                    let q: Box<dyn Query> = Box::new(TermQuery::new(
                        Term::from_field_text(field, t),
                        IndexRecordOption::WithFreqs,
                    ));
                    (Occur::Must, q)
                })
                .collect();
            per_field.push((Occur::Should, Box::new(BooleanQuery::new(all))));
        }
        must.push((Occur::Must, Box::new(BooleanQuery::new(per_field))));
    }
    if let Some(p) = project {
        let t: Box<dyn Query> = Box::new(TermQuery::new(
            Term::from_field_text(f.project, p),
            IndexRecordOption::Basic,
        ));
        must.push((Occur::Must, Box::new(ConstScoreQuery::new(t, 0.0))));
    }
    Box::new(BooleanQuery::new(must))
}

fn reader(index: &Index) -> IndexReader {
    index.reader_builder().reload_policy(ReloadPolicy::Manual).try_into().unwrap()
}

fn query(dir: &str, args: &[String]) {
    let (index, f) = open(dir);
    let (mut project, mut limit, mut reps, mut threads, mut qs) = (None, 20usize, 3usize, 1usize, vec![]);
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project" => { project = Some(args[i + 1].clone()); i += 1; }
            "--limit" => { limit = args[i + 1].parse().unwrap(); i += 1; }
            "--reps" => { reps = args[i + 1].parse().unwrap(); i += 1; }
            "--threads" => { threads = args[i + 1].parse().unwrap(); i += 1; }
            q => qs.push(q.to_string()),
        }
        i += 1;
    }
    let t0 = Instant::now();
    let r = reader(&index);
    let opened = t0.elapsed();
    println!("{{\"op\":\"open\",\"ms\":{:.2},\"segments\":{},\"mem\":\"{}\"}}", opened.as_secs_f64() * 1e3, r.searcher().segment_readers().len(), mem());
    for q in &qs {
        let run = || {
            let s = r.searcher();
            let t = Instant::now();
            let query = build_query(&f, q, project.as_deref());
            let (top, count) = s.search(&*query, &(TopDocs::with_limit(limit), Count)).unwrap();
            let ids: Vec<String> = top
                .iter()
                .take(limit)
                .map(|(_, a)| {
                    let d: TantivyDocument = s.doc(*a).unwrap();
                    d.get_first(f.id).and_then(|v| v.as_str()).unwrap_or("").to_string()
                })
                .collect();
            (t.elapsed().as_secs_f64() * 1e3, count, top.len(), ids)
        };
        let mut times = vec![];
        let mut last = (0.0, 0, 0, vec![]);
        for _ in 0..reps {
            if threads == 1 {
                last = run();
                times.push(last.0);
            } else {
                let res: Vec<_> = std::thread::scope(|sc| {
                    let hs: Vec<_> = (0..threads).map(|_| sc.spawn(run)).collect();
                    hs.into_iter().map(|h| h.join().unwrap()).collect()
                });
                for x in &res { times.push(x.0); }
                last = res.into_iter().next().unwrap();
            }
        }
        let first = times[0];
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!(
            "{{\"op\":\"query\",\"q\":{:?},\"scope\":{:?},\"threads\":{threads},\"matched\":{},\"hits\":{},\"top\":{:?},\"ms_first\":{:.2},\"ms_min\":{:.2},\"ms_med\":{:.2},\"ms_max\":{:.2},\"mem\":\"{}\"}}",
            q, project.as_deref().unwrap_or("all"), last.1, last.2, last.3, first, times[0], times[times.len() / 2], times[times.len() - 1], mem()
        );
    }
}

/// N task writes, as musterd would make them: the task's document deleted by id and added again
/// with its text (here: a body and one more note), a commit every B writes; the time of each
/// commit, and the searches' view refreshed after it.
fn write(dir: &str, args: &[String]) {
    let (index, f) = open(dir);
    let (mut n, mut batch, mut heap) = (200usize, 1usize, 15usize);
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--n" => { n = args[i + 1].parse().unwrap(); i += 1; }
            "--batch" => { batch = args[i + 1].parse().unwrap(); i += 1; }
            "--heap" => { heap = args[i + 1].parse().unwrap(); i += 1; }
            _ => {}
        }
        i += 1;
    }
    let r = reader(&index);
    let mut w: IndexWriter = index.writer_with_num_threads(1, heap * 1_000_000).unwrap();
    let mut per_write = vec![];
    let mut commits = vec![];
    let start = Instant::now();
    let mut pending = 0;
    let mut by_project: HashMap<usize, usize> = HashMap::new();
    for k in 0..n {
        let t = Instant::now();
        let p = format!("lt{:02}", 1 + k % 10);
        let num = 1 + *by_project.entry(k % 10).and_modify(|x| *x += 1).or_insert(0) as u64 * 7;
        w.delete_term(Term::from_field_text(f.id, &format!("{p}/{num}")));
        let task = Task {
            title: format!("the rewritten task {k} in a radio"),
            body: "the relay outage in a watchdog the radio anchor in a sync".into(),
            notes: vec!["the first note in a buffer".into(), format!("note {k} about the parser")],
        };
        w.add_document(doc(&f, &p, num, &task)).unwrap();
        pending += 1;
        if pending == batch {
            let c = Instant::now();
            w.commit().unwrap();
            r.reload().unwrap();
            commits.push(c.elapsed().as_secs_f64() * 1e3);
            pending = 0;
        }
        per_write.push(t.elapsed().as_secs_f64() * 1e3);
    }
    if pending > 0 {
        w.commit().unwrap();
        r.reload().unwrap();
    }
    let total = start.elapsed().as_secs_f64();
    w.wait_merging_threads().unwrap();
    let q = |v: &mut Vec<f64>, p: f64| {
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        if v.is_empty() { 0.0 } else { v[((v.len() - 1) as f64 * p) as usize] }
    };
    println!(
        "{{\"op\":\"write\",\"n\":{n},\"batch\":{batch},\"s_total\":{total:.2},\"writes_per_s\":{:.1},\"write_ms_p50\":{:.2},\"write_ms_p95\":{:.2},\"write_ms_max\":{:.2},\"commit_ms_p50\":{:.2},\"commit_ms_p95\":{:.2},\"commit_ms_max\":{:.2},\"segments\":{},\"bytes\":{},\"mem\":\"{}\"}}",
        n as f64 / total, q(&mut per_write, 0.5), q(&mut per_write, 0.95), q(&mut per_write, 1.0),
        q(&mut commits, 0.5), q(&mut commits, 0.95), q(&mut commits, 1.0),
        index.searchable_segment_ids().unwrap().len(), dir_size(dir), mem()
    );
}

/// Every task the query matches, its id a line (added in PR #448's audit).
fn ids(dir: &str, q: &str) {
    let (index, f) = open(dir);
    let s = reader(&index).searcher();
    let query = build_query(&f, q, None);
    let set = s.search(&*query, &tantivy::collector::DocSetCollector).unwrap();
    let mut out = String::new();
    for a in set {
        let d: TantivyDocument = s.doc(a).unwrap();
        out.push_str(d.get_first(f.id).and_then(|v| v.as_str()).unwrap_or(""));
        out.push('\n');
    }
    print!("{out}");
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    match a.get(1).map(String::as_str) {
        Some("build") => build(&a[2], &a[3], a[4].parse().unwrap()),
        Some("query") => query(&a[2], &a[3..]),
        Some("write") => write(&a[2], &a[3..]),
        Some("ids") => ids(&a[2], &a[3]),
        Some("analyze") => {
            let mut an = analyzer();
            for line in std::io::stdin().lock().lines() {
                let line: String = serde_json::from_str(&line.unwrap()).unwrap();
                let mut out = vec![];
                let mut s = an.token_stream(&line);
                while s.advance() { out.push(s.token().text.clone()); }
                println!("{}", serde_json::to_string(&out).unwrap());
            }
        }
        _ => eprintln!("s7bench build|query|write|ids|analyze ..."),
    }
}
