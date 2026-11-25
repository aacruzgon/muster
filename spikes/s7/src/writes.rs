//! Write cost, search while compaction is behind, and the long write-heavy memory run.
//!
//! **Write cost.** Each variant is timed from the client, one write at a time, 200 of each,
//! the variants interleaved, with a pause between writes (N4's rate is about 5 a second):
//!
//! - `store-create`, `store-edit`: production's `Store::create_task` and `Store::edit_task`
//!   (a title change), through `muster_store`, which writes the task, its event and its
//!   idempotency record over several round trips. `add_note` is still S5's stub, so there is no
//!   production add-note to time.
//! - `raw-*`: the same commits as one `BEGIN ... COMMIT` request each (task, event, request
//!   record; for a note also the note and the task's `rev`): `base` as today, `A` also writing
//!   the combined field `st` from Rust in the same commit (a create sets it, an edit rewrites
//!   its title and body, a note appends to it).
//! - `*-50`: an edit or a note on a task with 50 notes.
//! - `value-*`: today's writes with a `VALUE` subquery field `st_v` over the notes (defined only
//!   for this step and removed after it), the variant that needs no code in the store.
//!
//! Only `st` is kept up to date by A's writes here; `st_b3` and `st_t2` exist for the ranking
//! comparisons and are left as loaded.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use muster_core::{IdempotencyKey, Priority, ProjectKey, TaskKind, Title};
use muster_store::{EditGuard, NewTask, RequestHash, Store as _, StoredResponse, TaskPatch, WriteContext};
use serde_json::json;
use surrealdb::Surreal;
use surrealdb::engine::remote::ws::Client;

use crate::corpus;
use crate::search::{self, Ctx, K};

fn response<T>(_: &T) -> StoredResponse {
    StoredResponse {
        status: 201,
        content_type: "application/json".to_owned(),
        body: b"{}".to_vec(),
    }
}

fn ctx_now(n: u64) -> WriteContext {
    WriteContext {
        agent: "mac:w-build-3".parse().unwrap(),
        idempotency: IdempotencyKey::new(format!("s7-{}-{n}", std::process::id())).unwrap(),
        request_hash: RequestHash([7; 32]),
        now: jiff::Timestamp::now(),
    }
}

const EVENT_AND_REQUEST: &str = "
    CREATE event CONTENT { task: $task, task_rev: $rev, task_seq: 0, actor: 'mac:w-build-3',
        machine: 'mac', verb: $verb, before: NONE, after: $after, at: time::now() } RETURN NONE;
    CREATE type::record('request', ['mac:w-build-3', $key]) CONTENT { hash: $hash,
        response: { status: 201, content_type: 'application/json', body: <bytes> '{}' },
        created_at: time::now() } RETURN NONE;";

fn raw_create(a: bool) -> String {
    let st = if a { ", number = <int> $n, st = [$token, $title, $body]" } else { "" };
    format!(
        "BEGIN;
        LET $n = (UPDATE ONLY $project SET next_number += 1 RETURN BEFORE).next_number;
        LET $task = type::record('task', [$key_p, <int> $n]);
        LET $rev = 1;
        CREATE ONLY $task SET project = $project, title = $title, body = $body{st} RETURN NONE;
        {EVENT_AND_REQUEST}
        COMMIT;"
    )
}

fn raw_edit(a: bool) -> String {
    let st = if a { ", st = array::concat([$token, $title, body], array::slice(st, 3))" } else { "" };
    format!(
        "BEGIN;
        LET $rev = (UPDATE ONLY $task SET title = $title, rev += 1{st} RETURN AFTER).rev;
        {EVENT_AND_REQUEST}
        COMMIT;"
    )
}

fn raw_note(a: bool) -> String {
    let st = if a { ", st = array::append(st, $body)" } else { "" };
    format!(
        "BEGIN;
        LET $rev = (UPDATE ONLY $task SET rev += 1{st} RETURN AFTER).rev;
        CREATE note CONTENT {{ task: $task, author: 'mac:w-build-3', kind: 'progress', body: $body,
            created_at: time::now(), task_rev: $rev, task_seq: 0 }} RETURN NONE;
        {EVENT_AND_REQUEST}
        COMMIT;"
    )
}

pub struct Writer {
    pub db: Surreal<Client>,
    pub store: muster_store::SurrealStore,
    rng: fastrand::Rng,
    words: Vec<String>,
    seq: u64,
}

impl Writer {
    pub async fn open(seed: u64) -> Result<Self> {
        let docs_words: Vec<String> = (0..2000).map(corpus::syn_word).collect();
        Ok(Self {
            db: crate::env::musterd().await?,
            store: crate::env::store().await?,
            rng: fastrand::Rng::with_seed(seed),
            words: docs_words,
            seq: 0,
        })
    }

    fn text(&mut self, n: usize) -> String {
        (0..n).map(|_| self.words[self.rng.usize(..self.words.len()).min(self.rng.usize(..self.words.len()))].as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn key(&mut self) -> String {
        self.seq += 1;
        format!("s7-{}-{}-{}", std::process::id(), self.rng.u64(..), self.seq)
    }

    /// A task with `notes` notes (50, or the usual few), chosen at random.
    fn task(&mut self, fifty: bool) -> (String, u32) {
        let p = corpus::project_key(self.rng.u32(..corpus::PROJECTS));
        let n = if fifty {
            997 * self.rng.u32(1..=corpus::PER_PROJECT / 997)
        } else {
            loop {
                let n = self.rng.u32(1..=corpus::PER_PROJECT);
                if n % 997 != 0 {
                    break n;
                }
            }
        };
        (p, n)
    }

    async fn raw(&mut self, sql: &str, task: Option<(String, u32)>, verb: &str) -> Result<Duration> {
        let (p, task) = match task {
            Some(t) => (t.0.clone(), Some(t)),
            None => (corpus::project_key(self.rng.u32(..corpus::PROJECTS)), None),
        };
        let title = self.text(6);
        let body = self.text(40);
        let key = self.key();
        let mut q = self
            .db
            .query(sql.to_owned())
            .bind(("project", surrealdb::types::RecordId::new("project", p.clone())))
            .bind(("key_p", p.clone()))
            .bind(("token", corpus::project_token(&p)))
            .bind(("title", title))
            .bind(("body", body))
            .bind(("verb", verb.to_owned()))
            .bind(("after", json!({"title": "x"})))
            .bind(("key", key))
            .bind(("hash", "7".repeat(64)));
        if let Some(t) = &task {
            q = q.bind(("task", search::record(t)));
        }
        let started = Instant::now();
        q.await?.check().context(sql.lines().nth(1).unwrap_or("").to_owned())?;
        Ok(started.elapsed())
    }

    pub async fn op(&mut self, variant: &str) -> Result<Duration> {
        match variant {
            "store-create" => {
                let p: ProjectKey = corpus::project_key(self.rng.u32(..corpus::PROJECTS)).parse()?;
                let new = NewTask {
                    project: p,
                    title: Title::new(self.text(6))?,
                    body: self.text(40),
                    kind: TaskKind::Task,
                    priority: Priority::DEFAULT,
                    labels: Default::default(),
                    acceptance: Vec::new(),
                    files: Vec::new(),
                    blocks: Vec::new(),
                    parent: None,
                };
                self.seq += 1;
                let ctx = ctx_now(self.seq + self.rng.u64(..1 << 40));
                let started = Instant::now();
                self.store.create_task(&ctx, new, &response).await?;
                Ok(started.elapsed())
            }
            "store-edit" | "store-edit-50" => {
                let (p, n) = self.task(variant.ends_with("-50"));
                let id = muster_core::TaskId {
                    project: p.parse()?,
                    number: muster_core::TaskNumber::new(core::num::NonZeroU32::new(n).unwrap()),
                };
                let patch = TaskPatch {
                    title: Some(Title::new(self.text(6))?),
                    ..TaskPatch::default()
                };
                self.seq += 1;
                let ctx = ctx_now(self.seq + self.rng.u64(..1 << 40));
                let started = Instant::now();
                self.store.edit_task(&ctx, &id, patch, EditGuard::RespectClaim, &response).await?;
                Ok(started.elapsed())
            }
            "raw-base-create" => self.raw(&raw_create(false), None, "created").await,
            "raw-A-create" => self.raw(&raw_create(true), None, "created").await,
            "raw-base-edit" | "raw-base-edit-50" | "value-edit" | "value-edit-50" => {
                let t = self.task(variant.ends_with("-50"));
                self.raw(&raw_edit(false), Some(t), "edited").await
            }
            "raw-A-edit" | "raw-A-edit-50" => {
                let t = self.task(variant.ends_with("-50"));
                self.raw(&raw_edit(true), Some(t), "edited").await
            }
            "raw-base-note" | "raw-base-note-50" | "value-note" | "value-note-50" => {
                let t = self.task(variant.ends_with("-50"));
                self.raw(&raw_note(false), Some(t), "note_added").await
            }
            "raw-A-note" | "raw-A-note-50" => {
                let t = self.task(variant.ends_with("-50"));
                self.raw(&raw_note(true), Some(t), "note_added").await
            }
            "value-create" => self.raw(&raw_create(false), None, "created").await,
            other => anyhow::bail!("unknown write {other}"),
        }
    }
}

fn pct(xs: &mut [f64], p: f64) -> f64 {
    xs.sort_by(f64::total_cmp);
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_precision_loss)]
    let i = ((xs.len() - 1) as f64 * p).round() as usize;
    xs[i]
}

async fn time_variants(w: &mut Writer, variants: &[&str], each: usize, gap: Duration, out: &mut BTreeMap<String, Vec<f64>>) -> Result<()> {
    for _ in 0..each {
        for v in variants {
            let d = w.op(v).await.with_context(|| v.to_string())?;
            out.entry((*v).to_owned()).or_default().push(d.as_secs_f64() * 1e3);
            tokio::time::sleep(gap).await;
        }
    }
    Ok(())
}

pub async fn cost(each: usize) -> Result<()> {
    let mut w = Writer::open(0x57_0010).await?;
    let mut times: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let gap = Duration::from_millis(150);
    let main = [
        "store-create", "store-edit", "store-edit-50",
        "raw-base-create", "raw-A-create",
        "raw-base-edit", "raw-A-edit", "raw-base-edit-50", "raw-A-edit-50",
        "raw-base-note", "raw-A-note", "raw-base-note-50", "raw-A-note-50",
    ];
    time_variants(&mut w, &main, each, gap, &mut times).await?;
    // The VALUE subquery variant: defined now, timed, removed.
    let root = crate::env::root().await?;
    root.use_ns(crate::env::NAMESPACE).use_db(crate::env::DATABASE).await?;
    let started = Instant::now();
    root.query(
        "DEFINE FIELD st_v ON task TYPE option<array<string>> \
           VALUE array::concat([title, body], (SELECT VALUE body FROM note WHERE task = $parent.id)); \
         DEFINE INDEX task_st_v ON task FIELDS st_v FULLTEXT ANALYZER words BM25;",
    )
    .await?
    .check()?;
    eprintln!("st_v defined in {:?}", started.elapsed());
    crate::load::wait_compaction(&w.db).await?;
    let value = ["value-create", "value-edit", "value-edit-50", "value-note", "value-note-50", "store-edit"];
    let mut vtimes: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    time_variants(&mut w, &value, each, gap, &mut vtimes).await?;
    root.query("REMOVE INDEX task_st_v ON task; REMOVE FIELD st_v ON task;").await?.check()?;
    for (k, v) in vtimes {
        let k = if k == "store-edit" { "value-store-edit".to_owned() } else { k };
        times.insert(k, v);
    }
    let path = crate::env::results_dir().join("syn-writes.csv");
    let mut f = std::fs::File::create(&path)?;
    writeln!(f, "variant,n,p50_ms,p95_ms,max_ms")?;
    for (k, mut v) in times {
        let n = v.len();
        let (p50, p95, max) = (pct(&mut v, 0.5), pct(&mut v, 0.95), pct(&mut v, 1.0));
        writeln!(f, "{k},{n},{p50:.2},{p95:.2},{max:.2}")?;
        eprintln!("{k}: n {n}, p50 {p50:.2} ms, p95 {p95:.2} ms, max {max:.2} ms");
    }
    Ok(())
}

async fn run_probe(ctx: &Ctx, probe: &[crate::queries::Query], today: &crate::queries::Query) -> Result<(Vec<f64>, f64)> {
    let mut a = Vec::new();
    for q in probe {
        let t = Instant::now();
        search::a_top(ctx, "st", &q.text, None, false, K).await?;
        a.push(t.elapsed().as_secs_f64() * 1e3);
    }
    let t = Instant::now();
    search::store_search(ctx, &today.text, Some(&today.project)).await?;
    Ok((a, t.elapsed().as_secs_f64() * 1e3))
}

/// Pending changes per full-text index, from `INFO FOR INDEX`.
async fn pending(db: &Surreal<Client>) -> Result<serde_json::Value> {
    let mut m = serde_json::Map::new();
    for (index, table) in crate::load::FULLTEXT_INDEXES {
        let mut res = db.query(format!("INFO FOR INDEX {index} ON {table}")).await?;
        let v: Option<serde_json::Value> = res.take(0)?;
        m.insert(index.to_owned(), v.unwrap_or_default()["building"].clone());
    }
    Ok(serde_json::Value::Object(m))
}

/// A burst of A-style notes (8 writers, `burst` writes), then a probe every second: a few A
/// queries and one of today's, timed, with the indexes' pending changes, until compaction has
/// caught up and 20 more seconds have passed.
pub async fn lag(burst: usize) -> Result<()> {
    let ctx = Ctx::open(1).await?;
    let queries = crate::queries::read("syn")?;
    let probe: Vec<_> = queries.iter().filter(|q| q.freq != "rare").step_by(20).take(8).cloned().collect();
    let today = queries.iter().find(|q| q.freq == "mixed" && q.words == 2).unwrap().clone();
    let path = crate::env::results_dir().join("syn-lag.csv");
    let mut f = std::fs::File::create(&path)?;
    writeln!(f, "t_s,phase,a75_p50_ms,a75_max_ms,today_project_ms,pending_st,pending_title,pending_note")?;
    let started = Instant::now();
    let sample = |phase: &str, f: &mut std::fs::File, a: Vec<f64>, today_ms: f64, pend: &serde_json::Value| -> Result<()> {
        let mut a = a;
        let p50 = pct(&mut a, 0.5);
        let max = pct(&mut a, 1.0);
        let get = |k: &str| pend[k]["pending"].as_u64().unwrap_or(0);
        writeln!(
            f,
            "{:.1},{phase},{p50:.2},{max:.2},{today_ms:.1},{},{},{}",
            started.elapsed().as_secs_f64(),
            get("task_st"),
            get("task_title"),
            get("note_text")
        )?;
        eprintln!("{phase} t={:.0}s A75 p50 {p50:.1} ms max {max:.1}, today {today_ms:.0} ms, pending {}", started.elapsed().as_secs_f64(), pend);
        Ok(())
    };
    for _ in 0..5 {
        let (a, t) = run_probe(&ctx, &probe, &today).await?;
        let pend = pending(&ctx.db).await?;
        sample("before", &mut f, a, t, &pend)?;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    // The burst, on common-word tasks: notes, A-style.
    let mut writers = Vec::new();
    let per = burst / 8;
    for i in 0..8 {
        writers.push(tokio::spawn(async move {
            let mut w = Writer::open(0x57_0020 + i).await?;
            for _ in 0..per {
                w.op("raw-A-note").await?;
            }
            Ok::<_, anyhow::Error>(())
        }));
    }
    let burst_started = Instant::now();
    loop {
        let done = writers.iter().all(tokio::task::JoinHandle::is_finished);
        let (a, t) = run_probe(&ctx, &probe, &today).await?;
        let pend = pending(&ctx.db).await?;
        sample(if done { "after" } else { "burst" }, &mut f, a, t, &pend)?;
        if done {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    for w in writers {
        w.await??;
    }
    eprintln!("burst of {burst} notes took {:?}", burst_started.elapsed());
    let mut caught_up: Option<Instant> = None;
    loop {
        let (a, t) = run_probe(&ctx, &probe, &today).await?;
        let pend = pending(&ctx.db).await?;
        let idle = pend.as_object().unwrap().values().all(|b| b["pending"].as_u64().unwrap_or(0) == 0);
        sample(if idle { "caught-up" } else { "after" }, &mut f, a, t, &pend)?;
        if idle && caught_up.is_none() {
            caught_up = Some(Instant::now());
        }
        if caught_up.is_some_and(|c| c.elapsed() > Duration::from_secs(20)) {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Ok(())
}

/// N4's write rate for `minutes`: about 5 writes a second (a third creates, a third edits,
/// the rest notes, all A-style, so `st` is re-indexed as A would), and a search every 2
/// seconds (A, and today's within a project), with each write's latency logged.
pub async fn memory_run(minutes: u64) -> Result<()> {
    let ctx = Ctx::open(1).await?;
    let queries = crate::queries::read("syn")?;
    let mut w = Writer::open(0x57_0030).await?;
    let path = crate::env::results_dir().join("raw").join("syn-memory-writes.csv");
    let mut f = std::io::BufWriter::new(std::fs::File::create(&path)?);
    writeln!(f, "t_s,op,ms")?;
    let started = Instant::now();
    let end = Duration::from_secs(minutes * 60);
    let mut i: u64 = 0;
    let mut qi = 0;
    while started.elapsed() < end {
        let tick = Instant::now();
        let op = match i % 6 {
            0 | 1 => "raw-A-create",
            2 | 3 => "raw-A-edit",
            _ => "raw-A-note",
        };
        let d = w.op(op).await?;
        writeln!(f, "{:.1},{op},{:.2}", started.elapsed().as_secs_f64(), d.as_secs_f64() * 1e3)?;
        if i % 10 == 0 {
            let q = &queries[qi % queries.len()];
            qi += 7;
            let t = Instant::now();
            search::a_top(&ctx, "st", &q.text, None, false, K).await?;
            writeln!(f, "{:.1},search-A75,{:.2}", started.elapsed().as_secs_f64(), t.elapsed().as_secs_f64() * 1e3)?;
            let t = Instant::now();
            search::store_search(&ctx, &q.text, Some(&q.project)).await?;
            writeln!(f, "{:.1},search-0-project,{:.2}", started.elapsed().as_secs_f64(), t.elapsed().as_secs_f64() * 1e3)?;
            f.flush()?;
        }
        i += 1;
        if let Some(rest) = Duration::from_millis(200).checked_sub(tick.elapsed()) {
            tokio::time::sleep(rest).await;
        }
        if i % 1500 == 0 {
            eprintln!("{i} writes after {:?}", started.elapsed());
        }
    }
    f.flush()?;
    eprintln!("{i} writes in {:?}", started.elapsed());
    Ok(())
}
