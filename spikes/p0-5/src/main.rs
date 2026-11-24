//! P0.5: claim conflicts under 20 concurrent writers, through the `surrealdb`
//! 4.0.1 SDK's client-side transactions, over the WebSocket engine.
//!
//! Every write below has the shape `muster-store` will use: `db.begin()`,
//! read the record(s) with `tx.query`, decide in Rust, write with `tx.query`,
//! then `tx.commit()`. A conflict is classified by
//! `Error::query_details() == Some(&QueryError::TransactionConflict)`.
//!
//! Usage: `p0-5 <addr> <pass> [race|skew|throughput|isolation|all]`, with the
//! sizes taken from the environment (see `Cfg`).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use surrealdb::Surreal;
use surrealdb::engine::remote::ws::{Client, Ws};
use surrealdb::method::IsolationLevel;
use surrealdb::opt::auth::Root;
use surrealdb::types::{QueryError, RecordId, SurrealValue};
use tokio::sync::{Barrier, Mutex};

type Db = Surreal<Client>;

// ---------------------------------------------------------------------------
// Configuration and connections
// ---------------------------------------------------------------------------

struct Cfg {
    addr: String,
    pass: String,
    /// Claimers in the race and the throughput test (20).
    workers: usize,
    /// Race runs (200).
    runs: usize,
    /// Runs of each write-skew case (500).
    skew_runs: usize,
    /// Tasks in the throughput test (100).
    tasks: usize,
    /// Seconds the throughput test runs (30).
    secs: u64,
    /// Retries after the first attempt (3, as in docs/concurrency.md).
    retries: u32,
    /// How worker connections authenticate: `token` (sign in once as root,
    /// then `authenticate(token)` on each connection) or `password` (each
    /// connection signs in with the root password).
    auth: String,
}

fn env_or<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

async fn connect(cfg: &Cfg, db_name: &str) -> Result<Db> {
    let db = Surreal::new::<Ws>(cfg.addr.as_str()).await.context("connect")?;
    db.signin(Root { username: "root".into(), password: cfg.pass.clone() })
        .await
        .context("signin")?;
    db.use_ns("spike").use_db(db_name).await.context("use")?;
    Ok(db)
}

/// `n` worker connections, authenticated as `cfg.auth` says.
async fn connections(cfg: &Cfg, db_name: &str, n: usize) -> Result<Vec<Db>> {
    let mut out = Vec::with_capacity(n);
    if cfg.auth == "password" {
        for _ in 0..n {
            out.push(connect(cfg, db_name).await?);
        }
        return Ok(out);
    }
    let first = Surreal::new::<Ws>(cfg.addr.as_str()).await.context("connect")?;
    let token = first
        .signin(Root { username: "root".into(), password: cfg.pass.clone() })
        .await
        .context("signin")?;
    for _ in 0..n {
        let db = Surreal::new::<Ws>(cfg.addr.as_str()).await.context("connect")?;
        db.authenticate(token.access.clone()).await.context("authenticate")?;
        db.use_ns("spike").use_db(db_name).await.context("use")?;
        out.push(db);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Error classification: what muster-store will do
// ---------------------------------------------------------------------------

fn is_conflict(e: &surrealdb::Error) -> bool {
    matches!(e.query_details(), Some(QueryError::TransactionConflict))
}

/// Where in a transaction an error surfaced.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Stage {
    Begin,
    Read,
    Write,
    Commit,
}

#[derive(Debug)]
struct TxError {
    stage: Stage,
    err: surrealdb::Error,
}

trait At<T> {
    fn at(self, stage: Stage) -> std::result::Result<T, TxError>;
}

impl<T> At<T> for surrealdb::Result<T> {
    fn at(self, stage: Stage) -> std::result::Result<T, TxError> {
        self.map_err(|err| TxError { stage, err })
    }
}

/// Every distinct error seen, keyed by stage and text, with a count and its
/// `Debug` form, so the report quotes them exactly.
#[derive(Default)]
struct ErrorLog {
    seen: Mutex<BTreeMap<(Stage, String), (u64, String, bool)>>,
}

impl ErrorLog {
    async fn record(&self, e: &TxError) {
        let mut seen = self.seen.lock().await;
        let entry = seen
            .entry((e.stage, e.err.to_string()))
            .or_insert_with(|| (0, format!("{:?}", e.err), is_conflict(&e.err)));
        entry.0 += 1;
    }

    async fn print(&self, title: &str) {
        let seen = self.seen.lock().await;
        println!("  errors seen ({title}):");
        if seen.is_empty() {
            println!("    none");
        }
        for ((stage, text), (n, debug, conflict)) in seen.iter() {
            println!("    {n:>6} x at {stage:?} (conflict={conflict}): {text}");
            println!("           Debug: {debug}");
        }
    }
}

/// Jittered backoff inside the 200 ms budget of docs/concurrency.md:
/// attempt 1 waits 5-25 ms, 2 waits 10-50 ms, 3 waits 20-100 ms.
fn backoff(attempt: u32, seed: &AtomicU64) -> Duration {
    let base = 5u64 << (attempt - 1);
    let x = seed.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    let r = (x ^ (x >> 29)).wrapping_mul(0xBF58_476D_1CE4_E5B9) >> 33;
    Duration::from_millis(base + r % (base * 4 + 1))
}

fn rand_u64(seed: &AtomicU64) -> u64 {
    let x = seed.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn token(seed: &AtomicU64) -> String {
    (0..4).map(|_| format!("{:016x}", rand_u64(seed))).collect()
}

// ---------------------------------------------------------------------------
// The claim transaction
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, SurrealValue)]
struct ClaimRow {
    agent: String,
    token: String,
    epoch: u32,
}

#[derive(Debug, Clone, SurrealValue)]
struct TaskRow {
    status: String,
    claim: Option<ClaimRow>,
    claim_epoch: u32,
    rev: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClaimOutcome {
    Won { token: String, epoch: u32 },
    Held { by: String },
    Busy,
}

/// One attempt: read, decide in Rust, write, commit.
///
/// `gate`, when given, is awaited after the read and before the write, so
/// every racer has read the task as `open` before any of them writes.
async fn claim_once(
    db: &Db,
    id: &RecordId,
    agent: &str,
    seed: &AtomicU64,
    gate: Option<&Barrier>,
) -> std::result::Result<ClaimOutcome, TxError> {
    let tx = db.clone().begin().await.at(Stage::Begin)?;
    let mut res = tx
        .query("SELECT status, claim, claim_epoch, rev FROM ONLY $id")
        .bind(("id", id.clone()))
        .await
        .at(Stage::Read)?;
    let row: Option<TaskRow> = res.take(0).at(Stage::Read)?;
    let row = row.expect("task exists");
    if let Some(g) = gate {
        g.wait().await;
    }
    // The decision, as muster_core::decide_claim would make it.
    if row.status != "open" {
        let by = row.claim.map(|c| c.agent).unwrap_or_default();
        tx.cancel().await.at(Stage::Commit)?;
        return Ok(ClaimOutcome::Held { by });
    }
    let epoch = row.claim_epoch + 1;
    let tok = token(seed);
    tx.query(
        "UPDATE $id SET status = 'in_progress', \
            claim = { agent: $agent, token: $tok, epoch: $epoch }, \
            claim_epoch = $epoch, rev = $rev; \
         CREATE event SET task = $id, kind = 'claimed', agent = $agent, epoch = $epoch, at = time::now();",
    )
    .bind(("id", id.clone()))
    .bind(("agent", agent.to_owned()))
    .bind(("tok", tok.clone()))
    .bind(("epoch", epoch))
    .bind(("rev", row.rev + 1))
    .await
    .and_then(|r| r.check())
    .at(Stage::Write)?;
    tx.commit().await.at(Stage::Commit)?;
    Ok(ClaimOutcome::Won { token: tok, epoch })
}

#[derive(Debug, Default, Clone)]
struct Attempts {
    outcome: Option<ClaimOutcome>,
    conflicts: u32,
    /// Conflicts per stage.
    stages: Vec<Stage>,
    elapsed: Duration,
}

/// The single retry policy: up to `retries` retries of a conflict.
async fn claim_with_retry(
    db: &Db,
    id: &RecordId,
    agent: &str,
    retries: u32,
    seed: &AtomicU64,
    gate: Option<&Barrier>,
    log: &ErrorLog,
) -> Result<Attempts> {
    let start = Instant::now();
    let mut a = Attempts::default();
    let mut attempt = 0;
    loop {
        let g = if attempt == 0 { gate } else { None };
        match claim_once(db, id, agent, seed, g).await {
            Ok(o) => {
                a.outcome = Some(o);
                break;
            }
            Err(e) => {
                log.record(&e).await;
                if !is_conflict(&e.err) {
                    bail!("non-conflict error at {:?}: {}", e.stage, e.err);
                }
                a.conflicts += 1;
                a.stages.push(e.stage);
                if attempt == retries {
                    a.outcome = Some(ClaimOutcome::Busy);
                    break;
                }
                attempt += 1;
                tokio::time::sleep(backoff(attempt, seed)).await;
            }
        }
    }
    a.elapsed = start.elapsed();
    Ok(a)
}

// ---------------------------------------------------------------------------
// 1. The claim race: one task, 20 claimers, 200 runs
// ---------------------------------------------------------------------------

async fn race(cfg: &Cfg, gate_after_read: bool) -> Result<bool> {
    let db_name = if gate_after_read { "race_read" } else { "race_start" };
    let mode = if gate_after_read {
        "barrier after each racer's read (all 20 read `open`, then write)"
    } else {
        "barrier before begin"
    };
    println!("\n== 1. claim race: {} claimers, {} runs, {mode}", cfg.workers, cfg.runs);
    let admin = connect(cfg, db_name).await?;
    admin.query("REMOVE TABLE IF EXISTS task; REMOVE TABLE IF EXISTS event;").await?.check()?;
    let dbs = connections(cfg, db_name, cfg.workers).await?;
    let log = Arc::new(ErrorLog::default());
    let seed = Arc::new(AtomicU64::new(0x05_05));

    let mut winners_hist: BTreeMap<usize, usize> = BTreeMap::new();
    let mut attempts_hist: BTreeMap<u32, usize> = BTreeMap::new();
    let mut stage_hist: BTreeMap<Stage, usize> = BTreeMap::new();
    let mut busy = 0usize;
    let mut wrong_holder = 0usize;
    let mut db_mismatch = 0usize;
    let mut latencies: Vec<Duration> = Vec::new();
    let mut first_round_conflicts: BTreeMap<u32, usize> = BTreeMap::new();

    for run in 0..cfg.runs {
        let id = RecordId::new("task", run as i64);
        admin
            .query("CREATE $id SET status = 'open', claim = NONE, claim_epoch = 0, rev = 1")
            .bind(("id", id.clone()))
            .await?
            .check()?;
        let start = Arc::new(Barrier::new(cfg.workers));
        let gate = Arc::new(Barrier::new(cfg.workers));
        let mut handles = Vec::new();
        for (w, db) in dbs.iter().enumerate() {
            let (db, id, start, gate, log, seed) =
                (db.clone(), id.clone(), start.clone(), gate.clone(), log.clone(), seed.clone());
            let retries = cfg.retries;
            handles.push(tokio::spawn(async move {
                let agent = format!("pc:w-{w:02}");
                start.wait().await;
                let g = if gate_after_read { Some(&*gate) } else { None };
                let a = claim_with_retry(&db, &id, &agent, retries, &seed, g, &log).await;
                (agent, a)
            }));
        }
        let mut results = Vec::new();
        for h in handles {
            let (agent, a) = h.await?;
            results.push((agent, a?));
        }
        let winners: Vec<&(String, Attempts)> = results
            .iter()
            .filter(|(_, a)| matches!(a.outcome, Some(ClaimOutcome::Won { .. })))
            .collect();
        *winners_hist.entry(winners.len()).or_default() += 1;
        let winner = winners.first().map(|(agent, _)| agent.clone()).unwrap_or_default();
        let mut round_conflicts = 0;
        for (_, a) in &results {
            *attempts_hist.entry(a.conflicts + 1).or_default() += 1;
            for s in &a.stages {
                *stage_hist.entry(*s).or_default() += 1;
            }
            if a.conflicts > 0 {
                round_conflicts += 1;
            }
            latencies.push(a.elapsed);
            match &a.outcome {
                Some(ClaimOutcome::Busy) => busy += 1,
                Some(ClaimOutcome::Held { by }) if *by != winner => wrong_holder += 1,
                _ => {}
            }
        }
        *first_round_conflicts.entry(round_conflicts).or_default() += 1;
        // The database must agree: one claim, epoch 1, one event, the winner.
        let mut r = admin
            .query(
                "SELECT VALUE claim.agent FROM ONLY $id; \
                 SELECT VALUE claim_epoch FROM ONLY $id; \
                 RETURN count(SELECT VALUE id FROM event WHERE task = $id);",
            )
            .bind(("id", id.clone()))
            .await?;
        let agent: Option<String> = r.take(0)?;
        let epoch: Option<u32> = r.take(1)?;
        let events: Option<i64> = r.take(2)?;
        if winners.len() != 1
            || agent.as_deref() != Some(winner.as_str())
            || epoch != Some(1)
            || events != Some(1)
        {
            db_mismatch += 1;
            println!(
                "  run {run}: winners={} db agent={agent:?} epoch={epoch:?} events={events:?}",
                winners.len()
            );
        }
    }
    latencies.sort();
    let pct = |p: f64| latencies[((latencies.len() as f64 - 1.0) * p) as usize];
    println!("  winners per run (winners -> runs): {winners_hist:?}");
    println!("  attempts per claimer (attempts -> claimers): {attempts_hist:?}");
    println!("  racers that hit a conflict, per run (racers -> runs): {first_round_conflicts:?}");
    println!("  conflicts by stage: {stage_hist:?}");
    println!("  busy (retries exhausted): {busy}");
    println!("  refusals naming someone other than the winner: {wrong_holder}");
    println!("  runs where the database disagrees: {db_mismatch}");
    println!(
        "  time to answer per claimer: p50 {:?}, p99 {:?}, max {:?}",
        pct(0.50),
        pct(0.99),
        pct(1.0)
    );
    log.print("race").await;
    let ok = winners_hist.len() == 1
        && winners_hist.contains_key(&1)
        && busy == 0
        && wrong_holder == 0
        && db_mismatch == 0;
    println!("  RESULT: {}", if ok { "PASS" } else { "FAIL" });
    Ok(ok)
}

// ---------------------------------------------------------------------------
// 2a. Write skew: racing links and the counter:graph bump
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, SurrealValue)]
struct Edge {
    #[surreal(rename = "in")]
    from: RecordId,
    out: RecordId,
}

#[derive(Debug, PartialEq, Eq)]
enum LinkOutcome {
    Linked,
    Cycle,
    Busy,
}

/// `link from blocks to`: read every edge, check in Rust that `to` doesn't
/// reach `from`, then relate and, when `bump`, bump `counter:graph` and both
/// ends' `rev`.
async fn link_once(
    db: &Db,
    from: &RecordId,
    to: &RecordId,
    bump: bool,
    gate: Option<&Barrier>,
) -> std::result::Result<LinkOutcome, TxError> {
    let tx = db.clone().begin().await.at(Stage::Begin)?;
    let mut res = tx.query("SELECT in, out FROM blocks").await.at(Stage::Read)?;
    let edges: Vec<Edge> = res.take(0).at(Stage::Read)?;
    if let Some(g) = gate {
        g.wait().await;
    }
    let mut adj: HashMap<String, Vec<String>> = HashMap::new();
    for e in &edges {
        adj.entry(format!("{:?}", e.from)).or_default().push(format!("{:?}", e.out));
    }
    let (src, dst) = (format!("{to:?}"), format!("{from:?}"));
    let mut seen = HashSet::from([src.clone()]);
    let mut queue = VecDeque::from([src]);
    while let Some(n) = queue.pop_front() {
        if n == dst {
            tx.cancel().await.at(Stage::Commit)?;
            return Ok(LinkOutcome::Cycle);
        }
        for m in adj.get(&n).into_iter().flatten() {
            if seen.insert(m.clone()) {
                queue.push_back(m.clone());
            }
        }
    }
    let q = if bump {
        "RELATE $from->blocks->$to; \
         UPDATE $from SET rev += 1; UPDATE $to SET rev += 1; \
         UPSERT counter:graph SET n += 1;"
    } else {
        "RELATE $from->blocks->$to;"
    };
    tx.query(q)
        .bind(("from", from.clone()))
        .bind(("to", to.clone()))
        .await
        .and_then(|r| r.check())
        .at(Stage::Write)?;
    tx.commit().await.at(Stage::Commit)?;
    Ok(LinkOutcome::Linked)
}

async fn link_with_retry(
    db: &Db,
    from: &RecordId,
    to: &RecordId,
    bump: bool,
    retries: u32,
    seed: &AtomicU64,
    gate: Option<&Barrier>,
    log: &ErrorLog,
) -> Result<LinkOutcome> {
    let mut attempt = 0;
    loop {
        let g = if attempt == 0 { gate } else { None };
        match link_once(db, from, to, bump, g).await {
            Ok(o) => return Ok(o),
            Err(e) => {
                log.record(&e).await;
                if !is_conflict(&e.err) {
                    bail!("non-conflict error at {:?}: {}", e.stage, e.err);
                }
                if attempt == retries {
                    return Ok(LinkOutcome::Busy);
                }
                attempt += 1;
                tokio::time::sleep(backoff(attempt, seed)).await;
            }
        }
    }
}

async fn skew_links(cfg: &Cfg, bump: bool) -> Result<bool> {
    let label = if bump { "with counter:graph and rev bumps" } else { "control: no bumps" };
    println!("\n== 2a. racing links, {} runs, {label}", cfg.skew_runs);
    println!("  b->c and d->a exist; `link a blocks b` and `link c blocks d` race (barrier after each read)");
    let db_name = if bump { "skew_link" } else { "skew_link_ctl" };
    let admin = connect(cfg, db_name).await?;
    let dbs = connections(cfg, db_name, 2).await?;
    let log = ErrorLog::default();
    let seed = AtomicU64::new(0x2a);
    let mut hist: BTreeMap<String, usize> = BTreeMap::new();
    let mut cycles = 0;
    for _ in 0..cfg.skew_runs {
        admin
            .query(
                "REMOVE TABLE IF EXISTS blocks; REMOVE TABLE IF EXISTS task; REMOVE TABLE IF EXISTS counter;
                 DEFINE TABLE blocks TYPE RELATION FROM task TO task;
                 CREATE task:a, task:b, task:c, task:d SET status = 'open', rev = 1;
                 RELATE task:b->blocks->task:c; RELATE task:d->blocks->task:a;
                 UPSERT counter:graph SET n = 0;",
            )
            .await?
            .check()?;
        let gate = Barrier::new(2);
        let (a, b, c, d) = (
            RecordId::new("task", "a"),
            RecordId::new("task", "b"),
            RecordId::new("task", "c"),
            RecordId::new("task", "d"),
        );
        let (r1, r2) = tokio::join!(
            link_with_retry(&dbs[0], &a, &b, bump, cfg.retries, &seed, Some(&gate), &log),
            link_with_retry(&dbs[1], &c, &d, bump, cfg.retries, &seed, Some(&gate), &log),
        );
        let key = format!("{:?}/{:?}", r1?, r2?);
        *hist.entry(key).or_default() += 1;
        let mut r = admin
            .query("RETURN count(SELECT VALUE id FROM blocks)")
            .await?;
        let n: Option<i64> = r.take(0)?;
        if n == Some(4) {
            cycles += 1;
        }
    }
    println!("  outcomes (a->b / c->d -> runs): {hist:?}");
    println!("  runs that committed a cycle a->b->c->d->a: {cycles}");
    log.print(label).await;
    let ok = if bump { cycles == 0 } else { true };
    println!(
        "  RESULT: {}",
        if bump {
            if ok { "PASS" } else { "FAIL" }
        } else {
            "control (expected to show the skew)"
        }
    );
    Ok(ok)
}

// ---------------------------------------------------------------------------
// 2b. Write skew: a claim against a new blocker, and the dependants' rev bump
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum BlockerChange {
    /// `link a blocks b`, `a` open: bumps both ends' rev.
    Link,
    /// `reopen a`, `a` closed and already blocking `b`: bumps each dependant.
    Reopen,
}

/// What a committed transaction read, to test for a non-serializable pair.
#[derive(Debug, PartialEq, Eq)]
enum Seen {
    /// The claim committed having seen every blocker closed.
    ClaimedReady,
    /// The claim was refused (a blocker open, or the task held).
    ClaimRefused,
    /// The change committed having read `b` as `open`.
    ChangedSawOpen,
    /// The change committed having read `b` as `in_progress`.
    ChangedSawClaimed,
    Busy,
}

async fn claim_b_once(
    db: &Db,
    gate: Option<&Barrier>,
    seed: &AtomicU64,
) -> std::result::Result<Seen, TxError> {
    let tx = db.clone().begin().await.at(Stage::Begin)?;
    let mut res = tx
        .query(
            "SELECT VALUE status FROM ONLY task:b; \
             SELECT VALUE status FROM (SELECT VALUE in FROM blocks WHERE out = task:b);",
        )
        .await
        .at(Stage::Read)?;
    let status: Option<String> = res.take(0).at(Stage::Read)?;
    let blockers: Vec<String> = res.take(1).at(Stage::Read)?;
    if let Some(g) = gate {
        g.wait().await;
    }
    if status.as_deref() != Some("open") || blockers.iter().any(|s| s != "closed") {
        tx.cancel().await.at(Stage::Commit)?;
        return Ok(Seen::ClaimRefused);
    }
    tx.query(
        "UPDATE task:b SET status = 'in_progress', claim = { agent: 'pc:w-claim', token: $t, epoch: 1 }, \
         claim_epoch = 1, rev += 1",
    )
    .bind(("t", token(seed)))
    .await
    .and_then(|r| r.check())
    .at(Stage::Write)?;
    tx.commit().await.at(Stage::Commit)?;
    Ok(Seen::ClaimedReady)
}

async fn change_once(
    db: &Db,
    change: BlockerChange,
    bump: bool,
    gate: Option<&Barrier>,
) -> std::result::Result<Seen, TxError> {
    let tx = db.clone().begin().await.at(Stage::Begin)?;
    // Both changes read b: the link reads its end, the reopen its dependants.
    let mut res = tx.query("SELECT VALUE status FROM ONLY task:b").await.at(Stage::Read)?;
    let b_status: Option<String> = res.take(0).at(Stage::Read)?;
    if let Some(g) = gate {
        g.wait().await;
    }
    let q = match (change, bump) {
        (BlockerChange::Link, true) => {
            "RELATE task:a->blocks->task:b; UPDATE task:a SET rev += 1; UPDATE task:b SET rev += 1; \
             UPSERT counter:graph SET n += 1;"
        }
        (BlockerChange::Link, false) => {
            "RELATE task:a->blocks->task:b; UPDATE task:a SET rev += 1; UPSERT counter:graph SET n += 1;"
        }
        (BlockerChange::Reopen, true) => {
            "UPDATE task:a SET status = 'open', rev += 1; \
             UPDATE (SELECT VALUE out FROM blocks WHERE in = task:a) SET rev += 1;"
        }
        (BlockerChange::Reopen, false) => "UPDATE task:a SET status = 'open', rev += 1;",
    };
    tx.query(q).await.and_then(|r| r.check()).at(Stage::Write)?;
    tx.commit().await.at(Stage::Commit)?;
    Ok(if b_status.as_deref() == Some("open") {
        Seen::ChangedSawOpen
    } else {
        Seen::ChangedSawClaimed
    })
}

async fn retry<F, Fut>(
    retries: u32,
    seed: &AtomicU64,
    log: &ErrorLog,
    mut f: F,
) -> Result<Seen>
where
    F: FnMut(bool) -> Fut,
    Fut: std::future::Future<Output = std::result::Result<Seen, TxError>>,
{
    let mut attempt = 0;
    loop {
        match f(attempt == 0).await {
            Ok(s) => return Ok(s),
            Err(e) => {
                log.record(&e).await;
                if !is_conflict(&e.err) {
                    bail!("non-conflict error at {:?}: {}", e.stage, e.err);
                }
                if attempt == retries {
                    return Ok(Seen::Busy);
                }
                attempt += 1;
                tokio::time::sleep(backoff(attempt, seed)).await;
            }
        }
    }
}

async fn skew_blocker(cfg: &Cfg, change: BlockerChange, bump: bool) -> Result<bool> {
    let label = format!(
        "{change:?}, {}",
        if bump { "with the dependant's rev bump" } else { "control: no bump on b" }
    );
    println!("\n== 2b. claim b against `{change:?} a`, {} runs, {label}", cfg.skew_runs);
    let db_name = format!("skew_{change:?}_{bump}").to_lowercase();
    let admin = connect(cfg, &db_name).await?;
    let dbs = connections(cfg, &db_name, 2).await?;
    let log = ErrorLog::default();
    let seed = AtomicU64::new(0x2b);
    let setup = match change {
        BlockerChange::Link => {
            "CREATE task:a SET status = 'open', rev = 1; CREATE task:b SET status = 'open', claim_epoch = 0, rev = 1;"
        }
        BlockerChange::Reopen => {
            "CREATE task:a SET status = 'closed', rev = 1; CREATE task:b SET status = 'open', claim_epoch = 0, rev = 1; \
             RELATE task:a->blocks->task:b;"
        }
    };
    let mut hist: BTreeMap<String, usize> = BTreeMap::new();
    let mut skews = 0;
    let mut bad_state = 0;
    for _ in 0..cfg.skew_runs {
        admin
            .query(format!(
                "REMOVE TABLE IF EXISTS blocks; REMOVE TABLE IF EXISTS task; REMOVE TABLE IF EXISTS counter; \
                 DEFINE TABLE blocks TYPE RELATION FROM task TO task; {setup}"
            ))
            .await?
            .check()?;
        let gate = Barrier::new(2);
        let (c, x) = tokio::join!(
            retry(cfg.retries, &seed, &log, |first| claim_b_once(&dbs[0], first.then_some(&gate), &seed)),
            retry(cfg.retries, &seed, &log, |first| change_once(&dbs[1], change, bump, first.then_some(&gate))),
        );
        let (c, x) = (c?, x?);
        // Non-serializable: the claim saw every blocker closed, and the change
        // saw b open. No commit order explains both reads.
        if c == Seen::ClaimedReady && x == Seen::ChangedSawOpen {
            skews += 1;
        }
        let mut r = admin
            .query(
                "SELECT VALUE status FROM ONLY task:b; \
                 SELECT VALUE status FROM (SELECT VALUE in FROM blocks WHERE out = task:b);",
            )
            .await?;
        let b: Option<String> = r.take(0)?;
        let blockers: Vec<String> = r.take(1)?;
        // A claim that committed after the change would be a bug; one that
        // committed first is legal ("b keeps it, with the orchestrator told").
        if b.as_deref() == Some("in_progress")
            && blockers.iter().any(|s| s != "closed")
            && x == Seen::ChangedSawOpen
        {
            bad_state += 1;
        }
        *hist.entry(format!("{c:?}/{x:?}")).or_default() += 1;
    }
    println!("  outcomes (claim / change -> runs): {hist:?}");
    println!("  non-serializable pairs (claim saw b ready, change saw b open): {skews}");
    println!("  runs ending with b claimed under an open blocker the change didn't see claimed: {bad_state}");
    log.print(&label).await;
    let ok = if bump { skews == 0 && bad_state == 0 } else { true };
    println!(
        "  RESULT: {}",
        if bump {
            if ok { "PASS" } else { "FAIL" }
        } else {
            "control (expected to show the skew)"
        }
    );
    Ok(ok)
}

// ---------------------------------------------------------------------------
// 3. Throughput: 20 workers over 100 tasks, claim then release
// ---------------------------------------------------------------------------

async fn release(db: &Db, id: &RecordId, tok: &str) -> std::result::Result<(), TxError> {
    let tx = db.clone().begin().await.at(Stage::Begin)?;
    let mut res = tx
        .query("SELECT status, claim, claim_epoch, rev FROM ONLY $id")
        .bind(("id", id.clone()))
        .await
        .at(Stage::Read)?;
    let row: Option<TaskRow> = res.take(0).at(Stage::Read)?;
    let row = row.expect("task exists");
    let claim = row.claim.expect("held");
    assert_eq!(claim.token, tok, "released by its holder");
    tx.query(
        "UPDATE $id SET status = 'open', claim = NONE, \
            last_claim = { agent: $agent, token: $tok, epoch: $epoch, ended: 'released' }, rev = $rev; \
         CREATE event SET task = $id, kind = 'released', agent = $agent, epoch = $epoch, at = time::now();",
    )
    .bind(("id", id.clone()))
    .bind(("agent", claim.agent))
    .bind(("tok", claim.token))
    .bind(("epoch", claim.epoch))
    .bind(("rev", row.rev + 1))
    .await
    .and_then(|r| r.check())
    .at(Stage::Write)?;
    tx.commit().await.at(Stage::Commit)?;
    Ok(())
}

#[derive(Default)]
struct Counters {
    attempts: AtomicU64,
    conflicts: AtomicU64,
    claims: AtomicU64,
    held: AtomicU64,
    busy: AtomicU64,
    releases: AtomicU64,
    release_conflicts: AtomicU64,
}

#[derive(Debug, SurrealValue)]
struct EventRow {
    task: RecordId,
    kind: String,
    agent: String,
    epoch: u32,
}

async fn throughput(cfg: &Cfg) -> Result<bool> {
    println!(
        "\n== 3. throughput: {} workers over {} tasks for {} s (claim a random task; on a win, release it)",
        cfg.workers, cfg.tasks, cfg.secs
    );
    let admin = connect(cfg, "throughput").await?;
    admin.query("REMOVE TABLE IF EXISTS task; REMOVE TABLE IF EXISTS event;").await?.check()?;
    for t in 0..cfg.tasks {
        admin
            .query("CREATE $id SET status = 'open', claim = NONE, claim_epoch = 0, rev = 1")
            .bind(("id", RecordId::new("task", t as i64)))
            .await?
            .check()?;
    }
    let dbs = connections(cfg, "throughput", cfg.workers).await?;
    let c = Arc::new(Counters::default());
    let log = Arc::new(ErrorLog::default());
    let start = Arc::new(Barrier::new(cfg.workers));
    let deadline = Duration::from_secs(cfg.secs);
    let lat: Arc<Mutex<Vec<Duration>>> = Arc::new(Mutex::new(Vec::new()));
    let mut handles = Vec::new();
    for (w, db) in dbs.into_iter().enumerate() {
        let (c, log, start, lat) = (c.clone(), log.clone(), start.clone(), lat.clone());
        let (tasks, retries) = (cfg.tasks as u64, cfg.retries);
        handles.push(tokio::spawn(async move {
            let seed = AtomicU64::new(0x3000 + w as u64);
            let agent = format!("pc:w-{w:02}");
            start.wait().await;
            let t0 = Instant::now();
            while t0.elapsed() < deadline {
                let id = RecordId::new("task", (rand_u64(&seed) % tasks) as i64);
                let a = claim_with_retry(&db, &id, &agent, retries, &seed, None, &log).await?;
                lat.lock().await.push(a.elapsed);
                c.attempts.fetch_add(u64::from(a.conflicts) + 1, Ordering::Relaxed);
                c.conflicts.fetch_add(u64::from(a.conflicts), Ordering::Relaxed);
                match a.outcome {
                    Some(ClaimOutcome::Won { token, .. }) => {
                        c.claims.fetch_add(1, Ordering::Relaxed);
                        // Release with the same retry policy.
                        let mut attempt = 0;
                        loop {
                            match release(&db, &id, &token).await {
                                Ok(()) => {
                                    c.releases.fetch_add(1, Ordering::Relaxed);
                                    break;
                                }
                                Err(e) => {
                                    log.record(&e).await;
                                    if !is_conflict(&e.err) {
                                        bail!("release: {}", e.err);
                                    }
                                    c.release_conflicts.fetch_add(1, Ordering::Relaxed);
                                    attempt += 1;
                                    tokio::time::sleep(backoff(attempt.min(3), &seed)).await;
                                }
                            }
                        }
                    }
                    Some(ClaimOutcome::Held { .. }) => {
                        c.held.fetch_add(1, Ordering::Relaxed);
                    }
                    Some(ClaimOutcome::Busy) => {
                        c.busy.fetch_add(1, Ordering::Relaxed);
                    }
                    None => unreachable!(),
                }
            }
            anyhow::Ok(())
        }));
    }
    let t0 = Instant::now();
    for h in handles {
        h.await??;
    }
    let secs = t0.elapsed().as_secs_f64();
    let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
    let (attempts, conflicts, claims) = (get(&c.attempts), get(&c.conflicts), get(&c.claims));
    println!("  elapsed: {secs:.1} s");
    println!(
        "  claim transactions: {attempts}, conflicts: {conflicts} ({:.2} %)",
        100.0 * conflicts as f64 / attempts.max(1) as f64
    );
    println!(
        "  claims won: {claims} ({:.0} claims/s), refused as held: {}, busy after 3 retries: {}",
        claims as f64 / secs,
        get(&c.held),
        get(&c.busy)
    );
    println!(
        "  releases: {} ({:.0}/s), release conflicts: {}",
        get(&c.releases),
        get(&c.releases) as f64 / secs,
        get(&c.release_conflicts)
    );
    {
        let mut v = lat.lock().await;
        v.sort();
        let p = |q: f64| v[((v.len() as f64 - 1.0) * q) as usize];
        println!(
            "  claim answer time (all outcomes, retries included): p50 {:?}, p95 {:?}, p99 {:?}, max {:?}",
            p(0.50),
            p(0.95),
            p(0.99),
            p(1.0)
        );
    }
    println!(
        "  all committed transactions (claims + releases): {:.0}/s",
        (claims + get(&c.releases)) as f64 / secs
    );

    // The history: per task, events alternate claimed/released, epochs
    // increase by one, and the final claim_epoch equals the claim count.
    let mut r = admin.query("SELECT task, kind, agent, epoch FROM event ORDER BY task, epoch, kind").await?;
    let events: Vec<EventRow> = r.take(0)?;
    let mut per: BTreeMap<String, Vec<&EventRow>> = BTreeMap::new();
    for e in &events {
        per.entry(format!("{:?}", e.task)).or_default().push(e);
    }
    let mut violations = 0;
    let mut claim_events = 0u64;
    for (task, evs) in &per {
        let mut expect_epoch = 1;
        let mut i = 0;
        while i < evs.len() {
            let c = evs[i];
            claim_events += 1;
            let r = evs.get(i + 1);
            let paired = c.kind == "claimed"
                && c.epoch == expect_epoch
                && r.is_some_and(|r| r.kind == "released" && r.epoch == c.epoch && r.agent == c.agent);
            if !paired {
                violations += 1;
                println!("  {task}: bad history at epoch {expect_epoch}: {c:?} then {r:?}");
                break;
            }
            expect_epoch += 1;
            i += 2;
        }
    }
    let mut r = admin.query("RETURN math::sum(SELECT VALUE claim_epoch FROM task)").await;
    let epochs: Option<i64> = match r.as_mut() {
        Ok(r) => r.take(0).ok().flatten(),
        Err(_) => None,
    };
    println!(
        "  history: {} events, {claim_events} claims, sum of claim_epoch {epochs:?}, violations {violations}",
        events.len()
    );
    log.print("throughput").await;
    // Busy (exit 5, safe to retry) is an allowed answer; correctness is the
    // history.
    let ok = violations == 0 && claim_events == claims && epochs == Some(claims as i64);
    println!("  RESULT: {}", if ok { "PASS" } else { "FAIL" });
    Ok(ok)
}

// ---------------------------------------------------------------------------
// 0. Uncontended latency, per stage
// ---------------------------------------------------------------------------

async fn latency(cfg: &Cfg) -> Result<bool> {
    let n = 200usize;
    println!("\n== 0. uncontended claim latency: {n} claims in turn on one connection, per stage");
    let db = connections(cfg, "latency", 1).await?.remove(0);
    db.query("REMOVE TABLE IF EXISTS task; REMOVE TABLE IF EXISTS event;").await?.check()?;
    let seed = AtomicU64::new(7);
    let mut st: [Vec<Duration>; 5] = Default::default();
    for i in 0..n {
        let id = RecordId::new("task", i as i64);
        db.query("CREATE $id SET status = 'open', claim = NONE, claim_epoch = 0, rev = 1")
            .bind(("id", id.clone()))
            .await?
            .check()?;
        let t0 = Instant::now();
        let tx = db.clone().begin().await?;
        let t1 = Instant::now();
        let mut res = tx
            .query("SELECT status, claim, claim_epoch, rev FROM ONLY $id")
            .bind(("id", id.clone()))
            .await?;
        let row: Option<TaskRow> = res.take(0)?;
        let row = row.expect("task");
        let t2 = Instant::now();
        tx.query(
            "UPDATE $id SET status = 'in_progress', claim = { agent: 'pc:w', token: $tok, epoch: 1 }, \
                claim_epoch = 1, rev = $rev; \
             CREATE event SET task = $id, kind = 'claimed', agent = 'pc:w', epoch = 1, at = time::now();",
        )
        .bind(("id", id.clone()))
        .bind(("tok", token(&seed)))
        .bind(("rev", row.rev + 1))
        .await?
        .check()?;
        let t3 = Instant::now();
        tx.commit().await?;
        let t4 = Instant::now();
        for (k, d) in [t1 - t0, t2 - t1, t3 - t2, t4 - t3, t4 - t0].into_iter().enumerate() {
            st[k].push(d);
        }
    }
    // What makes begin slow: begin+cancel back to back, after a pause, and a
    // server-side transaction in one query string.
    let probe = |label: &str, v: &mut Vec<Duration>| {
        v.sort();
        println!("  {label:<46} p50 {:>10.3?}  p99 {:>10.3?}", v[v.len() / 2], v[(v.len() - 1) * 99 / 100]);
    };
    let (mut b1, mut c1, mut b2, mut q1, mut q2) = (vec![], vec![], vec![], vec![], vec![]);
    for _ in 0..100 {
        let t = Instant::now();
        let tx = db.clone().begin().await?;
        b1.push(t.elapsed());
        let t = Instant::now();
        tx.cancel().await?;
        c1.push(t.elapsed());
    }
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let t = Instant::now();
        let tx = db.clone().begin().await?;
        b2.push(t.elapsed());
        tx.cancel().await?;
    }
    for _ in 0..100 {
        let t = Instant::now();
        db.query("SELECT * FROM ONLY task:0").await?.check()?;
        q1.push(t.elapsed());
        let t = Instant::now();
        db.query("BEGIN; SELECT * FROM ONLY task:0; COMMIT;").await?.check()?;
        q2.push(t.elapsed());
    }
    probe("begin, after a cancel", &mut b1);
    probe("cancel", &mut c1);
    probe("begin, after a 100 ms pause", &mut b2);
    probe("plain query", &mut q1);
    probe("query `BEGIN; SELECT; COMMIT;`", &mut q2);
    let names = ["begin", "read", "write", "commit", "total"];
    for (k, v) in st.iter_mut().enumerate() {
        v.sort();
        println!(
            "  {:<7} p50 {:>10.3?}  p99 {:>10.3?}  max {:>10.3?}",
            names[k],
            v[v.len() / 2],
            v[(v.len() - 1) * 99 / 100],
            v[v.len() - 1]
        );
    }
    Ok(true)
}

/// Is `begin`'s cost tied to how the session authenticated?
async fn auth_probe(cfg: &Cfg) -> Result<()> {
    use surrealdb::opt::auth::Database;
    println!("\n== 0b. begin latency by how the session signed in (30 each)");
    let time_begin = |db: Db| async move {
        let mut v = Vec::new();
        for _ in 0..30 {
            let t = Instant::now();
            let tx = db.clone().begin().await?;
            v.push(t.elapsed());
            tx.cancel().await?;
        }
        v.sort();
        anyhow::Ok(v[v.len() / 2])
    };
    let t0 = Instant::now();
    let root = connect(cfg, "auth").await?;
    println!("  connect + root signin + use: {:?}", t0.elapsed());
    println!("  root signin:                 begin p50 {:?}", time_begin(root.clone()).await?);
    // No clone: begin(self) consumes the handle, cancel() hands it back.
    let mut own = connect(cfg, "auth").await?;
    let mut v = Vec::new();
    for _ in 0..30 {
        let t = Instant::now();
        let tx = own.begin().await?;
        v.push(t.elapsed());
        own = tx.cancel().await?;
    }
    v.sort();
    println!("  root signin, begin without clone (owned handle): begin p50 {:?}", v[v.len() / 2]);
    let mut v = Vec::new();
    for _ in 0..30 {
        let t = Instant::now();
        let _ = own.clone();
        v.push(t.elapsed());
    }
    v.sort();
    println!("  clone() alone, never used:   p50 {:?}", v[v.len() / 2]);
    root.query("DEFINE USER OVERWRITE probe ON DATABASE PASSWORD 'probe-pass' ROLES EDITOR").await?.check()?;
    let tok = root.signin(Root { username: "root".into(), password: cfg.pass.clone() }).await?;
    let t = Surreal::new::<Ws>(cfg.addr.as_str()).await?;
    t.authenticate(tok).await?;
    t.use_ns("spike").use_db("auth").await?;
    println!("  root, authenticate(token):   begin p50 {:?}", time_begin(t).await?);
    let d = Surreal::new::<Ws>(cfg.addr.as_str()).await?;
    d.signin(Database {
        namespace: "spike".into(),
        database: "auth".into(),
        username: "probe".into(),
        password: "probe-pass".into(),
    })
    .await?;
    d.use_ns("spike").use_db("auth").await?;
    println!("  database user (EDITOR):      begin p50 {:?}", time_begin(d.clone()).await?);
    let t = Instant::now();
    d.query("RETURN 1").await?.check()?;
    println!("  database user, plain query:  {:?}", t.elapsed());

    // A session authenticated with a token that then expires.
    root.query(
        "DEFINE USER OVERWRITE short ON ROOT PASSWORD 'short-pass' ROLES OWNER \
         DURATION FOR TOKEN 3s, FOR SESSION NONE",
    )
    .await?
    .check()?;
    let s0 = Surreal::new::<Ws>(cfg.addr.as_str()).await?;
    let tok = s0.signin(Root { username: "short".into(), password: "short-pass".into() }).await?;
    let s1 = Surreal::new::<Ws>(cfg.addr.as_str()).await?;
    s1.authenticate(tok).await?;
    s1.use_ns("spike").use_db("auth").await?;
    let before = s1.clone().begin().await.map(|_| ());
    tokio::time::sleep(Duration::from_secs(5)).await;
    let after = match s1.clone().begin().await {
        Ok(tx) => {
            let q = tx.query("RETURN 1").await.and_then(|r| r.check()).map(|_| ());
            let c = tx.commit().await.map(|_| ());
            format!("begin ok, query {}, commit {}", ok_or(&q), ok_or(&c))
        }
        Err(e) => format!("begin Err: {e}"),
    };
    let plain = s1.query("RETURN 1").await.and_then(|r| r.check()).map(|_| ());
    println!(
        "  token valid 3 s, session NONE: begin before expiry {}; 5 s later: {after}; plain query {}",
        ok_or(&before),
        ok_or(&plain)
    );
    let fresh = s0.signin(Root { username: "short".into(), password: "short-pass".into() }).await?;
    let fresh2 = fresh.access.clone();
    let re = s1.authenticate(fresh).await.map(|_| ());
    let plain = s1.query("RETURN 1").await.and_then(|r| r.check()).map(|_| ());
    println!("  same connection after authenticate(fresh token): plain query {}", ok_or(&plain));
    let s2 = Surreal::new::<Ws>(cfg.addr.as_str()).await?;
    s2.authenticate(fresh2).await?;
    s2.use_ns("spike").use_db("auth").await?;
    let new_conn = match s2.clone().begin().await {
        Ok(tx) => ok_or(&tx.commit().await.map(|_| ())),
        Err(e) => format!("begin Err: {e}"),
    };
    println!("  new connection with the fresh token: begin + commit -> {new_conn}");
    let again = match s1.clone().begin().await {
        Ok(tx) => ok_or(&tx.commit().await.map(|_| ())),
        Err(e) => format!("begin Err: {e}"),
    };
    println!("  same connection, authenticate(fresh token) -> {}; begin + commit -> {again}", ok_or(&re));
    root.query("REMOVE USER short ON ROOT; REMOVE USER probe ON DATABASE").await?.check()?;
    Ok(())
}

/// Which parameter names can be bound, and the default token duration of a
/// database user like `musterd`.
async fn names(cfg: &Cfg) -> Result<bool> {
    println!("\n== 5. protected parameter names, and a database user's default durations");
    let db = connect(cfg, "names").await?;
    for name in ["token", "auth", "session", "access", "tok", "claim_token"] {
        let r = db.query(format!("RETURN ${name}")).bind((name.to_owned(), 1)).await;
        let r = r.and_then(|r| r.check());
        println!("  bind ${name:<12} -> {}", ok_or(&r));
    }
    db.query("DEFINE USER OVERWRITE musterd ON DATABASE PASSWORD 'spike-only' ROLES EDITOR").await?.check()?;
    let mut r = db.query("RETURN (INFO FOR USER musterd ON DATABASE)").await?;
    let v: Option<String> = r.take(0)?;
    println!("  INFO FOR USER musterd ON DATABASE -> {}", v.unwrap_or_default());
    db.query("REMOVE USER musterd ON DATABASE").await?.check()?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// 4. Snapshot isolation
// ---------------------------------------------------------------------------

async fn val(tx: &surrealdb::method::Transaction<Client>, q: &str) -> surrealdb::Result<Option<i64>> {
    let mut r = tx.query(q.to_owned()).await?;
    r.take(0)
}

async fn isolation(cfg: &Cfg) -> Result<bool> {
    println!("\n== 4. isolation on SurrealKV");
    let a = connect(cfg, "iso").await?;
    let b = connect(cfg, "iso").await?;
    let reset = "REMOVE TABLE IF EXISTS x; REMOVE TABLE IF EXISTS request; \
                 DEFINE TABLE request; CREATE x:1 SET n = 0; CREATE x:2 SET n = 0;";
    let mut ok = true;

    // 4.1 the default level, and asking for SERIALIZABLE.
    println!("  4.1 begin() with no level, then .isolation(Snapshot), then .isolation(Serializable):");
    let t = a.clone().begin().await?;
    println!("    begin()                     -> ok, snapshot field {:?}", t.snapshot());
    t.cancel().await?;
    let t = a.clone().begin().isolation(IsolationLevel::Snapshot).await?;
    println!("    begin().isolation(Snapshot) -> ok");
    t.cancel().await?;
    match a.clone().begin().isolation(IsolationLevel::Serializable).await {
        Ok(t) => {
            println!("    begin().isolation(Serializable) -> ok (unexpected)");
            t.cancel().await?;
            ok = false;
        }
        Err(e) => println!(
            "    begin().isolation(Serializable) -> Err, conflict={}: {e}\n      Debug: {e:?}",
            is_conflict(&e)
        ),
    }
    match a.query("BEGIN TRANSACTION; SELECT * FROM x:1; COMMIT TRANSACTION;").await {
        Ok(r) => println!("    plain `BEGIN TRANSACTION` in a query -> ok ({} results)", r.num_statements()),
        Err(e) => println!("    plain `BEGIN TRANSACTION` in a query -> Err: {e}"),
    }

    // 4.2 the snapshot is taken at begin, and reads are repeatable.
    a.query(reset).await?.check()?;
    println!("  4.2 when the snapshot is taken:");
    let t1 = a.clone().begin().await?;
    b.query("UPDATE x:1 SET n = 1").await?.check()?;
    let first = val(&t1, "SELECT VALUE n FROM ONLY x:1").await?;
    b.query("UPDATE x:1 SET n = 2").await?.check()?;
    let second = val(&t1, "SELECT VALUE n FROM ONLY x:1").await?;
    t1.cancel().await?;
    println!(
        "    T1 begins; B commits n=1; T1 reads n={first:?}; B commits n=2; T1 reads n={second:?}"
    );
    println!(
        "    -> snapshot taken at {}, reads {}",
        if first == Some(0) { "begin" } else { "first read" },
        if first == second { "repeatable" } else { "NOT repeatable" }
    );
    if first != second {
        ok = false;
    }

    // 4.3 write-write: both write, then both commit.
    a.query(reset).await?.check()?;
    println!("  4.3 lost update, both write before either commits:");
    let t1 = a.clone().begin().await?;
    let t2 = b.clone().begin().await?;
    let n1 = val(&t1, "SELECT VALUE n FROM ONLY x:1").await?.unwrap_or(-1);
    let n2 = val(&t2, "SELECT VALUE n FROM ONLY x:1").await?.unwrap_or(-1);
    let w1 = t1.query(format!("UPDATE x:1 SET n = {}", n1 + 1)).await.and_then(|r| r.check());
    let w2 = t2.query(format!("UPDATE x:1 SET n = {}", n2 + 1)).await.and_then(|r| r.check());
    println!("    T1 read {n1}, T2 read {n2}; T1 write -> {}, T2 write -> {}", ok_or(&w1), ok_or(&w2));
    let c1 = t1.commit().await;
    let c2 = t2.commit().await;
    println!("    T1 commit -> {}", ok_or(&c1));
    println!("    T2 commit -> {}", ok_or(&c2));
    if let Err(e) = &c2 {
        println!("      Debug: {e:?}");
    }
    let mut r = a.query("SELECT VALUE n FROM ONLY x:1").await?;
    let n: Option<i64> = r.take(0)?;
    println!("    final n = {n:?} (T1's write; a lost update would need both commits ok)");
    if c1.is_ok() == c2.is_ok() {
        ok = false;
    }

    // 4.4 write-write: T1 commits before T2 writes.
    a.query(reset).await?.check()?;
    println!("  4.4 lost update, T1 commits before T2 writes:");
    let t1 = a.clone().begin().await?;
    let t2 = b.clone().begin().await?;
    let n2 = val(&t2, "SELECT VALUE n FROM ONLY x:1").await?.unwrap_or(-1);
    let w1 = t1.query("UPDATE x:1 SET n = 10").await.and_then(|r| r.check());
    let c1 = t1.commit().await;
    let w2 = t2.query(format!("UPDATE x:1 SET n = {}", n2 + 1)).await.and_then(|r| r.check());
    println!("    T2 read {n2}; T1 write -> {}, T1 commit -> {}; T2 write -> {}", ok_or(&w1), ok_or(&c1), ok_or(&w2));
    if let Err(e) = &w2 {
        println!("      Debug: {e:?}");
    }
    let c2 = t2.commit().await;
    println!("    T2 commit -> {}", ok_or(&c2));
    if let Err(e) = &c2 {
        println!("      Debug: {e:?}");
    }
    let mut r = a.query("SELECT VALUE n FROM ONLY x:1").await?;
    let n: Option<i64> = r.take(0)?;
    println!("    final n = {n:?}");
    if c2.is_ok() && w2.is_ok() {
        ok = false;
    }

    // 4.5 a write to a record the other only read: write skew commits.
    a.query(reset).await?.check()?;
    println!("  4.5 write skew (each reads both, writes a different record):");
    let t1 = a.clone().begin().await?;
    let t2 = b.clone().begin().await?;
    let _ = val(&t1, "SELECT VALUE n FROM ONLY x:2").await?;
    let _ = val(&t2, "SELECT VALUE n FROM ONLY x:1").await?;
    t1.query("UPDATE x:1 SET n = 1").await?.check()?;
    t2.query("UPDATE x:2 SET n = 1").await?.check()?;
    let c1 = t1.commit().await;
    let c2 = t2.commit().await;
    println!("    T1 commit -> {}, T2 commit -> {} (both ok = snapshot isolation, not serializable)", ok_or(&c1), ok_or(&c2));

    // 4.6 two transactions creating one new record (the idempotency record).
    a.query(reset).await?.check()?;
    println!("  4.6 two transactions CREATE the same new record request:['pc:w-1', 'k1']:");
    let t1 = a.clone().begin().await?;
    let t2 = b.clone().begin().await?;
    let q = "SELECT * FROM ONLY request:['pc:w-1', 'k1']";
    let r1 = t1.query(q).await?.take::<Option<surrealdb::types::Value>>(0)?;
    let r2 = t2.query(q).await?.take::<Option<surrealdb::types::Value>>(0)?;
    let create = "CREATE request:['pc:w-1', 'k1'] SET hash = 'h', response = 'r'";
    let w1 = t1.query(create).await.and_then(|r| r.check());
    let w2 = t2.query(create).await.and_then(|r| r.check());
    let c1 = t1.commit().await;
    let c2 = t2.commit().await;
    println!(
        "    reads: {} / {}; T1 create -> {}, T2 create -> {}; T1 commit -> {}, T2 commit -> {}",
        r1.is_some(),
        r2.is_some(),
        ok_or(&w1),
        ok_or(&w2),
        ok_or(&c1),
        ok_or(&c2)
    );
    if let Err(e) = &c2 {
        println!("      Debug: {e:?}");
    }
    if c1.is_ok() && c2.is_ok() {
        ok = false;
    }

    // 4.7 a read-only transaction refuses a write.
    let t = a.clone().begin().read_only().await?;
    println!("  4.7 begin().read_only(): snapshot field {:?}", t.snapshot());
    let w = t.query("UPDATE x:1 SET n = 99").await.and_then(|r| r.check());
    println!("    UPDATE in it -> {}", ok_or(&w));
    if w.is_ok() {
        ok = false;
    }
    let _ = t.cancel().await;

    // 4.8 a statement error inside a client-side transaction: what's left?
    a.query(reset).await?.check()?;
    println!("  4.8 a failing statement inside a client-side transaction:");
    let t = a.clone().begin().await?;
    t.query("UPDATE x:1 SET n = 5").await?.check()?;
    let bad = t.query("THROW 'nope'").await.and_then(|r| r.check());
    println!("    THROW -> {}", ok_or(&bad));
    let c = t.commit().await;
    let mut r = a.query("SELECT VALUE n FROM ONLY x:1").await?;
    let n: Option<i64> = r.take(0)?;
    println!("    commit after it -> {}; n = {n:?}", ok_or(&c));
    a.query(reset).await?.check()?;
    let t = a.clone().begin().await?;
    let mut r = t
        .query("UPDATE x:1 SET n = 6; THROW 'nope'; UPDATE x:2 SET n = 6;")
        .await?;
    let errs = r.take_errors();
    println!("    one query call `UPDATE x:1; THROW; UPDATE x:2` -> statement errors at {:?}", errs.keys().collect::<Vec<_>>());
    let c = t.commit().await;
    let mut r = a.query("SELECT VALUE n FROM ONLY x:1; SELECT VALUE n FROM ONLY x:2").await?;
    let (n1, n2): (Option<i64>, Option<i64>) = (r.take(0)?, r.take(1)?);
    println!("    commit after it -> {}; x:1.n = {n1:?}, x:2.n = {n2:?}", ok_or(&c));
    a.query(reset).await?.check()?;
    let mut r = a
        .query("BEGIN; UPDATE x:1 SET n = 7; THROW 'nope'; UPDATE x:2 SET n = 7; COMMIT;")
        .await?;
    let errs = r.take_errors();
    let mut first: Vec<_> = errs.iter().map(|(k, e)| (*k, e.to_string())).collect();
    first.sort();
    println!("    contrast, one server-side `BEGIN; UPDATE x:1; THROW; UPDATE x:2; COMMIT;` -> errors {first:?}");
    let mut r = a.query("SELECT VALUE n FROM ONLY x:1; SELECT VALUE n FROM ONLY x:2").await?;
    let (n1, n2): (Option<i64>, Option<i64>) = (r.take(0)?, r.take(1)?);
    println!("    after it: x:1.n = {n1:?}, x:2.n = {n2:?}");

    println!("  RESULT: {}", if ok { "PASS" } else { "FAIL" });
    Ok(ok)
}

fn ok_or<T>(r: &surrealdb::Result<T>) -> String {
    match r {
        Ok(_) => "ok".into(),
        Err(e) => format!("Err(conflict={}: {e})", is_conflict(e)),
    }
}

// ---------------------------------------------------------------------------

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let addr = args.next().unwrap_or_else(|| "127.0.0.1:18005".into());
    let pass = args.next().unwrap_or_else(|| "root-P0.5".into());
    let what = args.next().unwrap_or_else(|| "all".into());
    let cfg = Cfg {
        addr,
        pass,
        workers: env_or("P05_WORKERS", 20),
        runs: env_or("P05_RUNS", 200),
        skew_runs: env_or("P05_SKEW_RUNS", 500),
        tasks: env_or("P05_TASKS", 100),
        secs: env_or("P05_SECS", 30),
        retries: env_or("P05_RETRIES", 3),
        auth: env_or("P05_AUTH", "token".to_string()),
    };
    let v = connect(&cfg, "meta").await?.version().await?;
    println!("server version (via SDK): {v}");
    println!(
        "workers {}, runs {}, skew runs {}, tasks {}, secs {}, retries {}, worker auth {}",
        cfg.workers, cfg.runs, cfg.skew_runs, cfg.tasks, cfg.secs, cfg.retries, cfg.auth
    );
    let mut ok = true;
    let all = what == "all";
    if what == "auth" {
        auth_probe(&cfg).await?;
    }
    if all || what == "latency" {
        ok &= latency(&cfg).await?;
    }
    if all || what == "isolation" {
        ok &= isolation(&cfg).await?;
    }
    if all || what == "race" {
        ok &= race(&cfg, false).await?;
        ok &= race(&cfg, true).await?;
    }
    if all || what == "skew" {
        ok &= skew_links(&cfg, false).await?;
        ok &= skew_links(&cfg, true).await?;
        for change in [BlockerChange::Link, BlockerChange::Reopen] {
            ok &= skew_blocker(&cfg, change, false).await?;
            ok &= skew_blocker(&cfg, change, true).await?;
        }
    }
    if all || what == "names" {
        ok &= names(&cfg).await?;
    }
    if all || what == "throughput" {
        ok &= throughput(&cfg).await?;
    }
    println!("\nOVERALL: {}", if ok { "PASS" } else { "FAIL" });
    if !ok {
        std::process::exit(1);
    }
    Ok(())
}
