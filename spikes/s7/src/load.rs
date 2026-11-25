//! Setup and loading: production's namespace, database and users, the store's own migration,
//! then the spike's extra fields and indexes, then the corpus.
//!
//! The schema comes from `muster_store::migrate`, as musterd's admin applies it, so every
//! production index (`task_title`, `task_body`, `note_text`) is defined as production defines
//! it. The spike adds three combined fields, each `[project token, title, body, notes...]`,
//! with a FULLTEXT index of its own, before any row is written, so every index is built
//! incrementally by the writes, as in production:
//!
//! - `number`, the task's number, stored: the tie-break a pushed-down top-k honours
//!   (`ORDER BY s DESC, project, number`; `id.id` keeps pushdown but doesn't order ties);
//! - `st`, BM25(1.2, 0.75): approach A;
//! - `st_b3`, BM25(1.2, 0.3): A with less length normalisation;
//! - `st_t2`, BM25(1.2, 0.3), the title twice: A with the title weighted.
//!
//! Tasks and notes are written by root in batches of 100 (one `FOR` statement, one commit, per
//! batch), as S6's scale test loads them: a task at a time through the store, with its
//! idempotency record and event, would take hours at 500,000. The store's writes are timed on
//! their own (`writes.rs`).

use std::time::Instant;

use anyhow::{Context, Result};
use serde_json::json;
use surrealdb::Surreal;
use surrealdb::engine::remote::ws::Client;

use crate::corpus::{self, Doc};
use crate::env::{self, DATABASE, NAMESPACE};

pub const EXTRA_SCHEMA: &str = "
DEFINE FIELD IF NOT EXISTS number ON task TYPE option<int>;
DEFINE FIELD IF NOT EXISTS st    ON task TYPE option<array<string>>;
DEFINE FIELD IF NOT EXISTS st_b3 ON task TYPE option<array<string>>;
DEFINE FIELD IF NOT EXISTS st_t2 ON task TYPE option<array<string>>;
DEFINE INDEX IF NOT EXISTS task_st    ON task FIELDS st    FULLTEXT ANALYZER words BM25(1.2,0.75);
DEFINE INDEX IF NOT EXISTS task_st_b3 ON task FIELDS st_b3 FULLTEXT ANALYZER words BM25(1.2,0.3);
DEFINE INDEX IF NOT EXISTS task_st_t2 ON task FIELDS st_t2 FULLTEXT ANALYZER words BM25(1.2,0.3);
";

/// `$S7_SCHEMA`: `all` (the default: every combined field), `st` (only `st`, as A would add),
/// or `base` (production's schema alone). The index-size step loads a subset under `base` and
/// `st` and compares the disk.
fn schema_mode() -> String {
    std::env::var("S7_SCHEMA").unwrap_or_else(|_| "all".to_owned())
}

/// The extra schema for the mode.
fn extra_schema() -> String {
    match schema_mode().as_str() {
        "base" => String::new(),
        "st" => EXTRA_SCHEMA.lines().filter(|l| l.contains(" st ") || l.contains("task_st ")).collect::<Vec<_>>().join("\n"),
        _ => EXTRA_SCHEMA.to_owned(),
    }
}

pub const FULLTEXT_INDEXES: [(&str, &str); 6] = [
    ("task_title", "task"),
    ("task_body", "task"),
    ("note_text", "note"),
    ("task_st", "task"),
    ("task_st_b3", "task"),
    ("task_st_t2", "task"),
];

pub async fn setup() -> Result<()> {
    let users = env::users()?;
    let root = env::root().await?;
    root.query(format!(
        "DEFINE NAMESPACE IF NOT EXISTS {NAMESPACE}; USE NS {NAMESPACE}; \
         DEFINE DATABASE IF NOT EXISTS {DATABASE} STRICT; USE DB {DATABASE}; \
         DEFINE USER IF NOT EXISTS musterd ON DATABASE PASSWORD '{}' ROLES EDITOR \
           DURATION FOR TOKEN 1h, FOR SESSION NONE; \
         DEFINE USER IF NOT EXISTS muster_admin ON DATABASE PASSWORD '{}' ROLES OWNER \
           DURATION FOR TOKEN 1h, FOR SESSION NONE;",
        users.musterd, users.muster_admin
    ))
    .await?
    .check()?;
    let admin = muster_store::Connection::open(&muster_store::ConnectOptions::new(
        format!("ws://{}", env::address()),
        NAMESPACE,
        DATABASE,
        muster_store::Credentials::Database {
            username: "muster_admin".to_owned(),
            password: muster_store::Password::new(users.muster_admin),
        },
    ))
    .await?;
    let report = muster_store::migrate::migrate(&admin).await?;
    eprintln!("migrated: {report:?}");
    root.use_ns(NAMESPACE).use_db(DATABASE).await?;
    let extra = extra_schema();
    if !extra.is_empty() {
        root.query(extra).await?.check()?;
    }
    // Each project's token must stay one term through the analyzer.
    let tokens: Vec<String> = (0..corpus::PROJECTS)
        .map(|p| corpus::project_token(&corpus::project_key(p)))
        .collect();
    let mut res = root
        .query("RETURN array::map($t, |$w| search::analyze('words', $w))")
        .bind(("t", tokens.clone()))
        .await?;
    let analyzed: Vec<Vec<String>> = res.take(0)?;
    for (t, a) in tokens.iter().zip(&analyzed) {
        anyhow::ensure!(a == &vec![t.clone()], "project token {t} analyzes as {a:?}");
    }
    eprintln!("project tokens are single terms");
    Ok(())
}

/// The combined fields' arrays for a task.
pub fn combined(d: &Doc) -> (Vec<String>, Vec<String>) {
    let token = corpus::project_token(&d.p);
    let mut st = vec![token.clone(), d.title.clone(), d.body.clone()];
    st.extend(d.notes.iter().cloned());
    let mut t2 = vec![token, d.title.clone(), d.title.clone(), d.body.clone()];
    t2.extend(d.notes.iter().cloned());
    (st, t2)
}

const TASKS_BASE: &str = "FOR $r IN $rows { \
    CREATE type::record('task', [$r.p, $r.n]) CONTENT { \
      project: type::record('project', $r.p), title: $r.title, body: $r.body, rev: $r.rev } \
      RETURN NONE; };";
const TASKS_ST: &str = "FOR $r IN $rows { \
    CREATE type::record('task', [$r.p, $r.n]) CONTENT { \
      project: type::record('project', $r.p), title: $r.title, body: $r.body, rev: $r.rev, \
      number: $r.n, st: $r.st } RETURN NONE; };";
const TASKS: &str = "FOR $r IN $rows { \
    CREATE type::record('task', [$r.p, $r.n]) CONTENT { \
      project: type::record('project', $r.p), title: $r.title, body: $r.body, rev: $r.rev, \
      number: $r.n, st: $r.st, st_b3: $r.st, st_t2: $r.t2 } RETURN NONE; };";
const NOTES: &str = "FOR $r IN $rows { \
    CREATE note CONTENT { task: type::record('task', [$r.p, $r.n]), author: 'mac:w-build-3', \
      kind: 'progress', body: $r.body, created_at: time::now(), task_rev: $r.rev, task_seq: 0 } \
      RETURN NONE; };";

/// Sends one statement, which commits whole or not at all; after an error, `probe` (a count)
/// says whether it landed, and it is sent again only if it didn't.
async fn send_once(db: &Surreal<Client>, stmt: &str, rows: &serde_json::Value, probe: &str, want: usize) -> Result<()> {
    for attempt in 0..10 {
        match db.query(stmt).bind(("rows", rows.clone())).await.and_then(surrealdb::IndexedResults::check) {
            Ok(_) => return Ok(()),
            Err(e) => eprintln!("attempt {attempt}: {e}"),
        }
        let mut res = db.query(probe).await?;
        let found: Option<usize> = res.take(0)?;
        if found.unwrap_or(0) >= want {
            return Ok(());
        }
        tokio::time::sleep(core::time::Duration::from_secs(2)).await;
    }
    anyhow::bail!("not loaded after 10 tries")
}

pub async fn load(name: &str, jobs: usize) -> Result<()> {
    let mut docs = corpus::read(name)?;
    // `$S7_PROJECTS`: load only the first so many projects (the index-size step).
    if let Some(n) = std::env::var("S7_PROJECTS").ok().and_then(|v| v.parse::<usize>().ok()) {
        docs.truncate(n * corpus::PER_PROJECT as usize);
    }
    let started = Instant::now();
    let mut workers = Vec::new();
    for w in 0..jobs {
        let mine: Vec<Doc> = docs
            .iter()
            .filter(|d| d.p[1..].parse::<usize>().unwrap() % jobs == w)
            .cloned()
            .collect();
        workers.push(tokio::spawn(async move { load_some(mine, started).await }));
    }
    for w in workers {
        w.await??;
    }
    eprintln!("loaded {} tasks in {:?}", docs.len(), started.elapsed());
    Ok(())
}

async fn load_some(docs: Vec<Doc>, started: Instant) -> Result<()> {
    let db = env::root().await?;
    db.use_ns(NAMESPACE).use_db(DATABASE).await?;
    let mut last_project = String::new();
    for batch in docs.chunks(100) {
        let p = &batch[0].p;
        if *p != last_project {
            db.query(format!(
                "UPSERT project:{p} SET name = '{p}', next_number = {};",
                corpus::PER_PROJECT + 1
            ))
            .await?
            .check()?;
            last_project.clone_from(p);
        }
        let (first, last) = (batch[0].n, batch[batch.len() - 1].n);
        anyhow::ensure!(batch.iter().all(|d| d.p == *p), "a batch is one project's");
        let tasks: Vec<_> = batch
            .iter()
            .map(|d| {
                let (st, t2) = combined(d);
                json!({ "p": d.p, "n": d.n, "title": d.title, "body": d.body,
                        "rev": 1 + d.notes.len(), "st": st, "t2": t2 })
            })
            .collect();
        let notes: Vec<_> = batch
            .iter()
            .flat_map(|d| {
                d.notes.iter().enumerate().map(move |(i, b)| {
                    json!({ "p": d.p, "n": d.n, "body": b, "rev": 2 + i })
                })
            })
            .collect();
        let range = format!("task:['{p}', {first}]..=['{p}', {last}]");
        let tasks_sql = match schema_mode().as_str() {
            "base" => TASKS_BASE,
            "st" => TASKS_ST,
            _ => TASKS,
        };
        send_once(
            &db,
            tasks_sql,
            &json!(tasks),
            &format!("SELECT VALUE count() FROM {range} GROUP ALL"),
            batch.len(),
        )
        .await
        .context("tasks")?;
        if !notes.is_empty() {
            send_once(
                &db,
                NOTES,
                &json!(notes),
                &format!(
                    "SELECT VALUE count() FROM note WHERE task >= task:['{p}', {first}] \
                     AND task <= task:['{p}', {last}] GROUP ALL"
                ),
                notes.len(),
            )
            .await
            .context("notes")?;
        }
        if last % 2000 == 0 {
            eprintln!("{p} up to {last} after {:?}", started.elapsed());
        }
    }
    Ok(())
}

/// Polls `INFO FOR INDEX` on every full-text index until none has queued or pending changes,
/// and prints what it saw.
pub async fn wait_compaction(db: &Surreal<Client>) -> Result<serde_json::Value> {
    let started = Instant::now();
    loop {
        let mut all = serde_json::Map::new();
        let mut idle = true;
        for (index, table) in FULLTEXT_INDEXES {
            // An index this schema mode doesn't define answers with an error: nothing to wait for.
            let Ok(mut res) = db.query(format!("INFO FOR INDEX {index} ON {table}")).await else {
                continue;
            };
            let Ok(Some(info)) = res.take::<Option<serde_json::Value>>(0) else {
                continue;
            };
            let b = &info["building"];
            let busy = b["queued"].as_bool().unwrap_or(false)
                || b["pending"].as_u64().unwrap_or(0) > 0
                || b["compacting"].as_bool().unwrap_or(false)
                || b["active"].as_bool().unwrap_or(false);
            idle &= !busy;
            all.insert(index.to_owned(), info);
        }
        if idle {
            eprintln!("compaction caught up after {:?}", started.elapsed());
            return Ok(serde_json::Value::Object(all));
        }
        if started.elapsed().as_secs() % 30 < 2 {
            eprintln!("waiting for compaction: {}", serde_json::Value::Object(all.clone()));
        }
        tokio::time::sleep(core::time::Duration::from_secs(2)).await;
    }
}
