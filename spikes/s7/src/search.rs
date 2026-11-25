//! The approaches, each as a prototype outside production's code path. Every statement is a
//! read-only `SELECT`. Each returns its top `K` with scores and the server's own time for its
//! statements (the WebSocket response's per-statement `time`, summed).
//!
//! - `0`: production's `Store::search`, through `muster_store` itself.
//! - `0r`: production's statements, sent here with stats, ranked as production ranks.
//! - `D1`: `0r` with `SELECT VALUE [id, score]` arrays.
//! - `D13`: `D1` with every word's and field's statement sent at once, each on its own
//!   connection.
//! - `D12`: `D1` with the rarest word first, the other words scored only on its hits with
//!   `id IN $ids`, in batches.
//! - `D123`: `D12` with its statements concurrent.
//! - `A75`, `A30`, `At2`: one top-k statement over a combined field (`st`, `st_b3`, `st_t2`),
//!   `ORDER BY s DESC, project, number LIMIT K` (stored fields: the only tie-break a pushed-down
//!   top-k honours); within a project, the project's token is a query word.
//! - `Af`: `A75` within a project by `AND project = $project`, which loses pushdown.
//! - `B<field>-<M>`: A's top M, re-scored exactly by today's rule with `id IN $ids`.
//! - `C<M>`: per word, a title-or-body union top M and the notes' top M, intersected here, with
//!   `D123` as the fallback when fewer than K survive.
//! - `R`: an in-memory index in this process (`memindex.rs`), exact by today's rule.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use muster_core::{ProjectKey, SearchText};
use surrealdb::Surreal;
use surrealdb::engine::remote::ws::Client;
use surrealdb::types::{Array, Number, RecordId, RecordIdKey, SurrealValue, Value};

use crate::corpus;
use crate::text::Analyzer;

pub const K: usize = 20;

/// A task: its project key and number.
pub type Id = (String, u32);

#[derive(Debug, Default, Clone)]
pub struct Outcome {
    pub hits: Vec<(Id, f64)>,
    /// The server's time for the statements, summed.
    pub server: Duration,
    pub statements: usize,
    /// Rows the client received.
    pub rows: usize,
    /// For C: whether it fell back.
    pub fallback: bool,
    /// Time spent decoding and ranking in the client, where measured separately.
    pub decode: Duration,
}

pub fn id_of(r: &RecordId) -> Result<Id> {
    let RecordIdKey::Array(key) = &r.key else {
        anyhow::bail!("not a task id: {r:?}");
    };
    let (p, n) = <(String, u32)>::from_value(Value::Array(key.clone()))
        .map_err(|e| anyhow::anyhow!("task id: {e}"))?;
    Ok((p, n))
}

pub fn record(id: &Id) -> RecordId {
    let key: Array = vec![
        Value::String(id.0.clone()),
        Value::Number(Number::Int(i64::from(id.1))),
    ]
    .into();
    RecordId::new("task", key)
}

fn project_record(p: &str) -> RecordId {
    RecordId::new("project", p.to_owned())
}

fn bound(p: &str, n: i64) -> RecordId {
    let key: Array = vec![Value::String(p.to_owned()), Value::Number(Number::Int(n))].into();
    RecordId::new("task", key)
}

pub struct Ctx {
    pub store: muster_store::SurrealStore,
    pub db: Surreal<Client>,
    /// Connections for the concurrent variants.
    pub pool: Vec<Surreal<Client>>,
    pub analyzer: Analyzer,
    pub mem: Option<Arc<crate::memindex::MemIndex>>,
}

impl Ctx {
    pub async fn open(pool: usize) -> Result<Self> {
        let mut conns = Vec::new();
        for _ in 0..pool {
            conns.push(crate::env::musterd().await?);
        }
        Ok(Self {
            store: crate::env::store().await?,
            db: crate::env::musterd().await?,
            pool: conns,
            analyzer: Analyzer::default(),
            mem: None,
        })
    }

    /// The query's words in production's order (by their terms), each once.
    pub fn words(&self, text: &str) -> Vec<String> {
        let mut by_term: BTreeMap<String, String> = BTreeMap::new();
        for w in text.split_whitespace() {
            by_term.entry(self.analyzer.stem(w)).or_insert_with(|| w.to_owned());
        }
        by_term.into_values().collect()
    }
}

/// One statement's bindings.
type Binds = Vec<(&'static str, Value)>;

/// Sends `sql` with `binds`, returns each statement's rows as values, and adds the server's
/// time to `out`.
async fn send(db: &Surreal<Client>, sql: &str, binds: Binds, out: &mut Outcome) -> Result<Vec<Value>> {
    let mut q = db.query(sql.to_owned());
    for b in binds {
        q = q.bind(b);
    }
    let mut res = q.with_stats().await?;
    let n = res.num_statements();
    let mut values = Vec::with_capacity(n);
    for i in 0..n {
        let (stats, value) = res.take::<Value>(i).context("a statement's result")?;
        out.server += stats.execution_time.unwrap_or_default();
        out.statements += 1;
        values.push(value.with_context(|| format!("statement {i} of {sql}"))?);
    }
    Ok(values)
}

/// `[id, score]` rows, as `SELECT VALUE [x, search::score(1)]` returns them.
fn pairs(v: Value, out: &mut Outcome) -> Result<Vec<(Id, f64)>> {
    let rows = <Vec<(RecordId, f64)>>::from_value(v).map_err(|e| anyhow::anyhow!("rows: {e}"))?;
    out.rows += rows.len();
    rows.iter().map(|(r, s)| Ok((id_of(r)?, *s))).collect()
}

/// One word's matches in one task (production's `WordHit`).
#[derive(Debug, Default, Clone, Copy)]
pub struct WordHit {
    pub title: Option<f64>,
    pub body: Option<f64>,
    pub note: Option<f64>,
}

impl WordHit {
    fn add_to(&self, sum: &mut f64) {
        for s in [self.title, self.body, self.note].into_iter().flatten() {
            *sum += s;
        }
    }
}

pub type Hits = HashMap<Id, WordHit>;

fn merge(hits: &mut Hits, title: Vec<(Id, f64)>, body: Vec<(Id, f64)>, notes: Vec<(Id, f64)>) {
    for (id, s) in title {
        hits.entry(id).or_default().title = Some(s);
    }
    for (id, s) in body {
        hits.entry(id).or_default().body = Some(s);
    }
    for (id, s) in notes {
        let best = &mut hits.entry(id).or_default().note;
        *best = Some(best.map_or(s, |o: f64| o.max(s)));
    }
}

/// Production's ranking over every word's hits, in word order: a task every word found,
/// scored by the sum of each word's title, body and best note, highest first, then by id.
pub fn rank_exact(per_word: &[Hits], k: usize) -> Vec<(Id, f64)> {
    let Some(first) = per_word.first() else {
        return Vec::new();
    };
    let mut found: Vec<(Id, f64)> = Vec::new();
    'task: for (id, h) in first {
        let mut sum = 0.0;
        h.add_to(&mut sum);
        for other in &per_word[1..] {
            match other.get(id) {
                Some(h) => h.add_to(&mut sum),
                None => continue 'task,
            }
        }
        found.push((id.clone(), sum));
    }
    sort_hits(&mut found);
    found.truncate(k);
    found
}

pub fn sort_hits(found: &mut [(Id, f64)]) {
    found.sort_by(|(ia, a), (ib, b)| b.total_cmp(a).then_with(|| ia.cmp(ib)));
}

// ---------------------------------------------------------------------------------------------
// 0 and D
// ---------------------------------------------------------------------------------------------

const TITLE: &str = "SELECT id AS found, search::score(1) AS score FROM task WHERE title @1@ $word";
const BODY: &str = "SELECT id AS found, search::score(1) AS score FROM task WHERE body @1@ $word";
const NOTE: &str = "SELECT task AS found, search::score(1) AS score FROM note WHERE body @1@ $word";
const P_TITLE: &str = " AND project = $project";
const P_NOTE: &str = " AND task > $first AND task < $past";

#[derive(Debug, SurrealValue)]
struct HitRow {
    found: RecordId,
    score: f64,
}

fn rows(v: Value, out: &mut Outcome) -> Result<Vec<(Id, f64)>> {
    let rows = <Vec<HitRow>>::from_value(v).map_err(|e| anyhow::anyhow!("rows: {e}"))?;
    out.rows += rows.len();
    rows.iter().map(|r| Ok((id_of(&r.found)?, r.score))).collect()
}

fn scope_binds(project: Option<&str>) -> Binds {
    match project {
        Some(p) => vec![
            ("project", Value::RecordId(project_record(p))),
            ("first", Value::RecordId(bound(p, 0))),
            ("past", Value::RecordId(bound(p, 1 << 32))),
        ],
        None => Vec::new(),
    }
}

/// The three statements of one word, as production writes them, or as `VALUE` arrays.
fn word_sql(project: Option<&str>, values: bool) -> [String; 3] {
    let (pt, pn) = if project.is_some() { (P_TITLE, P_NOTE) } else { ("", "") };
    let fix = |s: &str| {
        if values {
            s.replace("id AS found, search::score(1) AS score", "VALUE [id, search::score(1)]")
                .replace("task AS found, search::score(1) AS score", "VALUE [task, search::score(1)]")
        } else {
            s.to_owned()
        }
    };
    [
        format!("{}{pt}", fix(TITLE)),
        format!("{}{pt}", fix(BODY)),
        format!("{}{pn}", fix(NOTE)),
    ]
}

pub async fn store_search(ctx: &Ctx, q: &str, project: Option<&str>) -> Result<Outcome> {
    use muster_store::Store as _;
    let text = SearchText::new(q)?;
    let key: Option<ProjectKey> = project.map(str::parse).transpose()?;
    let hits = ctx
        .store
        .search(key.as_ref(), &text, core::num::NonZeroU32::new(u32::try_from(K)?).unwrap())
        .await?;
    Ok(Outcome {
        hits: hits
            .into_iter()
            .map(|h| ((h.task.project.as_str().to_owned(), h.task.number.get()), f64::NAN))
            .collect(),
        ..Outcome::default()
    })
}

/// `0r` and `D1`: each word's three statements in one request, the words one after another.
pub async fn per_word(ctx: &Ctx, q: &str, project: Option<&str>, values: bool) -> Result<Outcome> {
    let mut out = Outcome::default();
    let mut per_word = Vec::new();
    let sql = word_sql(project, values).join("; ");
    for w in ctx.words(q) {
        let mut binds = scope_binds(project);
        binds.push(("word", Value::String(w)));
        let res = send(&ctx.db, &sql, binds, &mut out).await?;
        let started = Instant::now();
        let mut it = res.into_iter();
        let mut f = |out: &mut Outcome| -> Result<Vec<(Id, f64)>> {
            let v = it.next().unwrap();
            if values { pairs(v, out) } else { rows(v, out) }
        };
        let (t, b, n) = (f(&mut out)?, f(&mut out)?, f(&mut out)?);
        let mut hits = Hits::new();
        merge(&mut hits, t, b, n);
        // Production stops when no task is left.
        let empty = hits.is_empty();
        per_word.push(hits);
        out.decode += started.elapsed();
        if empty {
            break;
        }
    }
    let started = Instant::now();
    out.hits = rank_exact(&per_word, K);
    out.decode += started.elapsed();
    Ok(out)
}

/// `D13`: every word's every statement at once, each on a connection of its own.
pub async fn concurrent(ctx: &Ctx, q: &str, project: Option<&str>) -> Result<Outcome> {
    let words = ctx.words(q);
    let sqls = word_sql(project, true);
    let mut tasks = Vec::new();
    let mut i = 0;
    for w in &words {
        for sql in &sqls {
            let db = ctx.pool[i % ctx.pool.len()].clone();
            i += 1;
            let mut binds = scope_binds(project);
            binds.push(("word", Value::String(w.clone())));
            let sql = sql.clone();
            tasks.push(tokio::spawn(async move {
                let mut out = Outcome::default();
                let mut res = send(&db, &sql, binds, &mut out).await?;
                let p = pairs(res.remove(0), &mut out)?;
                Ok::<_, anyhow::Error>((p, out))
            }));
        }
    }
    let mut out = Outcome::default();
    let mut parts = Vec::new();
    for t in tasks {
        let (p, o) = t.await??;
        out.server += o.server;
        out.statements += o.statements;
        out.rows += o.rows;
        parts.push(p);
    }
    let started = Instant::now();
    let mut per_word = Vec::new();
    let mut it = parts.into_iter();
    for _ in &words {
        let mut hits = Hits::new();
        merge(&mut hits, it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
        per_word.push(hits);
    }
    out.hits = rank_exact(&per_word, K);
    out.decode = started.elapsed();
    Ok(out)
}

/// How many ids one `id IN` statement takes.
const BATCH: usize = 5_000;
/// Above this many candidates, the rarest word's hits are too many to re-score by id, and
/// `D12` asks the other words whole, as `D1` does.
const RESCORE_CAP: usize = 30_000;
/// The estimate's cap per field.
const ESTIMATE: usize = 1_000;

const R_TITLE: &str = "SELECT VALUE [id, search::score(1)] FROM task WHERE id IN $ids AND title @1@ $word";
const R_BODY: &str = "SELECT VALUE [id, search::score(1)] FROM task WHERE id IN $ids AND body @1@ $word";
const R_NOTE: &str = "SELECT VALUE [task, search::score(1)] FROM note WHERE task IN $ids AND body @1@ $word";

/// Exact scores of `word` for the tasks `ids`, every field, in batches.
async fn rescore(
    dbs: &[Surreal<Client>],
    ids: &[Id],
    word: &str,
    concurrent: bool,
    out: &mut Outcome,
) -> Result<Hits> {
    let sql = format!("{R_TITLE}; {R_BODY}; {R_NOTE}");
    let mut hits = Hits::new();
    let batches: Vec<Vec<Value>> = ids
        .chunks(BATCH)
        .map(|c| c.iter().map(|id| Value::RecordId(record(id))).collect())
        .collect();
    if concurrent && batches.len() > 1 {
        let mut tasks = Vec::new();
        for (i, b) in batches.into_iter().enumerate() {
            let db = dbs[i % dbs.len()].clone();
            let sql = sql.clone();
            let word = word.to_owned();
            tasks.push(tokio::spawn(async move {
                let mut o = Outcome::default();
                let binds = vec![("ids", Value::Array(b.into())), ("word", Value::String(word))];
                let res = send(&db, &sql, binds, &mut o).await?;
                Ok::<_, anyhow::Error>((res, o))
            }));
        }
        for t in tasks {
            let (res, o) = t.await??;
            out.server += o.server;
            out.statements += o.statements;
            let mut it = res.into_iter();
            let (a, b, c) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
            merge(&mut hits, pairs(a, out)?, pairs(b, out)?, pairs(c, out)?);
        }
    } else {
        for b in batches {
            let binds = vec![("ids", Value::Array(b.into())), ("word", Value::String(word.to_owned()))];
            let res = send(&dbs[0], &sql, binds, out).await?;
            let mut it = res.into_iter();
            let (a, b, c) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
            merge(&mut hits, pairs(a, out)?, pairs(b, out)?, pairs(c, out)?);
        }
    }
    Ok(hits)
}

/// `D12` and `D123`.
pub async fn rarest_first(ctx: &Ctx, q: &str, project: Option<&str>, concurrent_: bool) -> Result<Outcome> {
    let words = ctx.words(q);
    let mut out = Outcome::default();
    // How many hits each word has, up to ESTIMATE per field: a cheap scan with no score.
    let est_sql = format!(
        "SELECT VALUE id FROM task WHERE title @1@ $word LIMIT {ESTIMATE}; \
         SELECT VALUE id FROM task WHERE body @1@ $word LIMIT {ESTIMATE}; \
         SELECT VALUE id FROM note WHERE body @1@ $word LIMIT {ESTIMATE}"
    );
    let mut sizes = Vec::new();
    if words.len() > 1 {
        for w in &words {
            let res = send(&ctx.db, &est_sql, vec![("word", Value::String(w.clone()))], &mut out).await?;
            let n: usize = res
                .into_iter()
                .map(|v| if let Value::Array(a) = v { a.len() } else { 0 })
                .sum();
            sizes.push(n);
        }
    } else {
        sizes.push(0);
    }
    let mut order: Vec<usize> = (0..words.len()).collect();
    order.sort_by_key(|i| sizes[*i]);
    // The rarest word, whole.
    let first = &words[order[0]];
    let sql = word_sql(project, true).join("; ");
    let mut binds = scope_binds(project);
    binds.push(("word", Value::String(first.clone())));
    let res = send(&ctx.db, &sql, binds, &mut out).await?;
    let mut it = res.into_iter();
    let (a, b, c) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
    let mut hits0 = Hits::new();
    merge(&mut hits0, pairs(a, &mut out)?, pairs(b, &mut out)?, pairs(c, &mut out)?);
    let mut per_word: Vec<Option<Hits>> = vec![None; words.len()];
    let mut alive: Vec<Id> = hits0.keys().cloned().collect();
    per_word[order[0]] = Some(hits0);
    for &i in &order[1..] {
        if alive.is_empty() {
            break;
        }
        let hits = if alive.len() > RESCORE_CAP {
            // Too many to ask by id: the word whole.
            let mut binds = scope_binds(project);
            binds.push(("word", Value::String(words[i].clone())));
            let res = send(&ctx.db, &sql, binds, &mut out).await?;
            let mut it = res.into_iter();
            let (a, b, c) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
            let mut h = Hits::new();
            merge(&mut h, pairs(a, &mut out)?, pairs(b, &mut out)?, pairs(c, &mut out)?);
            h
        } else {
            alive.sort();
            let dbs = if concurrent_ { &ctx.pool[..] } else { std::slice::from_ref(&ctx.db) };
            rescore(dbs, &alive, &words[i], concurrent_, &mut out).await?
        };
        alive.retain(|id| hits.contains_key(id));
        per_word[i] = Some(hits);
    }
    let started = Instant::now();
    // In production's word order, so the sums add up alike.
    let ordered: Vec<Hits> = if alive.is_empty() {
        Vec::new()
    } else {
        per_word.into_iter().map(|h| h.unwrap_or_default()).collect()
    };
    out.hits = rank_exact(&ordered, K);
    out.decode = started.elapsed();
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// A and B
// ---------------------------------------------------------------------------------------------

#[derive(Debug, SurrealValue)]
struct ScoreRow {
    id: RecordId,
    s: f64,
}

/// A's statement. The limit is a literal: `LIMIT $limit`, a bound parameter, loses top-k
/// pushdown on 4.0.1 (its plan's `Sort` has no `keep` and its scan no `topk_pushdown`).
pub fn a_sql(field: &str, filter: bool, limit: usize) -> String {
    let extra = if filter { " AND project = $project" } else { "" };
    format!(
        "SELECT id, search::score(1) AS s FROM task WHERE {field} @1@ $text{extra} \
         ORDER BY s DESC, project, number LIMIT {limit}"
    )
}

/// The text A asks of a combined field: the words, and within a project its token.
pub fn a_text(ctx: &Ctx, q: &str, project: Option<&str>, filter: bool) -> String {
    let words = ctx.words(q).join(" ");
    match project {
        Some(p) if !filter => format!("{} {words}", corpus::project_token(p)),
        _ => words,
    }
}

pub async fn a_top(ctx: &Ctx, field: &str, q: &str, project: Option<&str>, filter: bool, limit: usize) -> Result<Outcome> {
    let mut out = Outcome::default();
    let mut binds: Binds = vec![("text", Value::String(a_text(ctx, q, project, filter)))];
    if filter {
        binds.push(("project", Value::RecordId(project_record(project.context("a project")?))));
    }
    let mut res = send(&ctx.db, &a_sql(field, filter, limit), binds, &mut out).await?;
    let started = Instant::now();
    let rows = <Vec<ScoreRow>>::from_value(res.remove(0)).map_err(|e| anyhow::anyhow!("rows: {e}"))?;
    out.rows = rows.len();
    out.hits = rows.iter().map(|r| Ok((id_of(&r.id)?, r.s))).collect::<Result<_>>()?;
    out.decode = started.elapsed();
    Ok(out)
}

/// B: A's top `m`, then today's exact scores for those tasks, every word in one request.
pub async fn b_rerank(ctx: &Ctx, field: &str, q: &str, project: Option<&str>, m: usize) -> Result<Outcome> {
    let mut out = a_top(ctx, field, q, project, false, m).await?;
    let ids: Vec<Value> = out.hits.iter().map(|(id, _)| Value::RecordId(record(id))).collect();
    let words = ctx.words(q);
    if ids.is_empty() {
        out.hits.clear();
        return Ok(out);
    }
    let mut sql = Vec::new();
    let mut binds: Binds = vec![("ids", Value::Array(ids.into()))];
    const NAMES: [&str; 8] = ["w0", "w1", "w2", "w3", "w4", "w5", "w6", "w7"];
    for (i, w) in words.iter().enumerate() {
        let name = NAMES[i];
        for s in [R_TITLE, R_BODY, R_NOTE] {
            sql.push(s.replace("$word", &format!("${name}")));
        }
        binds.push((name, Value::String(w.clone())));
    }
    let res = send(&ctx.db, &sql.join("; "), binds, &mut out).await?;
    let started = Instant::now();
    let mut it = res.into_iter();
    let mut per_word = Vec::new();
    for _ in &words {
        let (a, b, c) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
        let mut h = Hits::new();
        merge(&mut h, pairs(a, &mut out)?, pairs(b, &mut out)?, pairs(c, &mut out)?);
        per_word.push(h);
    }
    out.hits = rank_exact(&per_word, K);
    out.decode += started.elapsed();
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// C
// ---------------------------------------------------------------------------------------------

/// C: per word, the union top `m` over title and body and the notes' top `m`, one request for
/// all words; a task's word score is its union score plus its best note among those; the
/// tasks every word's lists hold are ranked by the sum. Fewer than K left falls back to
/// `D123`. Across all projects only.
pub async fn c_union(ctx: &Ctx, q: &str, m: usize) -> Result<Outcome> {
    let words = ctx.words(q);
    let mut out = Outcome::default();
    let mut sql = Vec::new();
    // M is a literal: a bound `LIMIT $m` loses pushdown.
    let mut binds: Binds = Vec::new();
    const NAMES: [&str; 8] = ["w0", "w1", "w2", "w3", "w4", "w5", "w6", "w7"];
    for (i, w) in words.iter().enumerate() {
        let n = NAMES[i];
        sql.push(format!(
            "SELECT id, search::score(1) + search::score(2) AS s FROM task \
             WHERE title @1@ ${n} OR body @2@ ${n} ORDER BY s DESC, project, number LIMIT {m}"
        ));
        sql.push(format!(
            "SELECT task AS id, search::score(1) AS s FROM note WHERE body @1@ ${n} \
             ORDER BY s DESC LIMIT {m}"
        ));
        binds.push((n, Value::String(w.clone())));
    }
    let res = send(&ctx.db, &sql.join("; "), binds, &mut out).await?;
    let mut it = res.into_iter();
    let mut per_word = Vec::new();
    for _ in &words {
        let union = <Vec<ScoreRow>>::from_value(it.next().unwrap()).map_err(|e| anyhow::anyhow!("{e}"))?;
        let notes = <Vec<ScoreRow>>::from_value(it.next().unwrap()).map_err(|e| anyhow::anyhow!("{e}"))?;
        out.rows += union.len() + notes.len();
        let mut h = Hits::new();
        for r in union {
            h.entry(id_of(&r.id)?).or_default().title = Some(r.s);
        }
        for r in notes {
            let best = &mut h.entry(id_of(&r.id)?).or_default().note;
            *best = Some(best.map_or(r.s, |o: f64| o.max(r.s)));
        }
        per_word.push(h);
    }
    let ranked = rank_exact(&per_word, K);
    if ranked.len() < K {
        let mut fb = rarest_first(ctx, q, None, true).await?;
        fb.server += out.server;
        fb.statements += out.statements;
        fb.rows += out.rows;
        fb.fallback = true;
        return Ok(fb);
    }
    out.hits = ranked;
    Ok(out)
}
