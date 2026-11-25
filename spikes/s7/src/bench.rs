//! The query runner: one approach, one pass over a corpus's query set, each query within its
//! project and across all. Writes a CSV row per run to `results/raw/` and the hits to
//! `$S7_DATA/hits/`, both named `<corpus>-<approach>-<pass>`.
//!
//! Times are taken in the client around the whole call: the WebSocket round trips, the
//! server's work, the transfer and the decode. `server_ms` is the sum of the statements'
//! own times as the server reports them.

use std::io::Write;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Result, bail};
use serde_json::json;

use crate::queries;
use crate::search::{self, Ctx, K, Outcome};

/// `corpus` is a corpus's name (`syn`, `real`), or `real:hand` for the hand-judged queries over
/// the realistic corpus, which run across all projects only.
pub async fn run(corpus_arg: &str, approach: &str, pass: &str, only: Option<&str>) -> Result<()> {
    let (corpus, set) = corpus_arg.split_once(':').unwrap_or((corpus_arg, ""));
    let queries = queries::read(&if set.is_empty() { corpus.to_owned() } else { format!("{corpus}-{set}") })?;
    let only = if set == "hand" { Some("all") } else { only };
    let mut ctx = Ctx::open(12).await?;
    if approach == "R" || approach.starts_with("BR") {
        let docs = crate::corpus::read(corpus)?;
        let before = rss_kib();
        let idx = crate::memindex::MemIndex::build(&docs);
        drop(docs);
        let after = rss_kib();
        let line = json!({
            "corpus": corpus, "build_secs": idx.build_secs, "index_bytes": idx.bytes(),
            "rss_before_kib": before, "rss_after_kib": after,
        });
        eprintln!("in-memory index: {line}");
        let dir = crate::env::results_dir();
        std::fs::write(dir.join(format!("{corpus}-memindex.json")), line.to_string())?;
        ctx.mem = Some(Arc::new(idx));
    }
    let raw = crate::env::results_dir().join("raw");
    std::fs::create_dir_all(&raw)?;
    let hits_dir = crate::env::data_dir().join("hits");
    std::fs::create_dir_all(&hits_dir)?;
    let name = if set.is_empty() {
        format!("{corpus}-{approach}-{pass}")
    } else {
        format!("{corpus}{set}-{approach}-{pass}")
    };
    let mut csv = std::io::BufWriter::new(std::fs::File::create(raw.join(format!("{name}.csv")))?);
    writeln!(csv, "qid,words,freq,scope,client_ms,server_ms,decode_ms,statements,rows,fallback,n,io_some_avg10")?;
    let mut hits = std::io::BufWriter::new(std::fs::File::create(hits_dir.join(format!("{name}.jsonl")))?);
    let started = Instant::now();
    // S7_LIMIT=n runs every n-th query only: a smoke test, never a measurement.
    let step: usize = std::env::var("S7_LIMIT").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
    // S7_PER_CELL=n runs only the first n queries of each of the nine cells (`retime`'s cap for
    // the slow approaches).
    let per_cell: usize = std::env::var("S7_PER_CELL").ok().and_then(|v| v.parse().ok()).unwrap_or(usize::MAX);
    for (i, q) in queries.iter().enumerate().step_by(step) {
        if q.id % queries::PER_CELL >= per_cell {
            continue;
        }
        for scope in ["project", "all"] {
            if only.is_some_and(|o| o != scope) {
                continue;
            }
            let project = (scope == "project").then_some(q.project.as_str());
            let Some(out) = one(&ctx, approach, &q.text, project).await? else {
                continue;
            };
            writeln!(
                csv,
                "{},{},{},{scope},{:.3},{:.3},{:.3},{},{},{},{},{}",
                q.id,
                q.words,
                q.freq,
                out.1.as_secs_f64() * 1e3,
                out.0.server.as_secs_f64() * 1e3,
                out.0.decode.as_secs_f64() * 1e3,
                out.0.statements,
                out.0.rows,
                u8::from(out.0.fallback),
                out.0.hits.len(),
                io_some()
            )?;
            let ids: Vec<_> = out.0.hits.iter().map(|((p, n), s)| json!([p, n, s])).collect();
            serde_json::to_writer(&mut hits, &json!({"qid": q.id, "scope": scope, "hits": ids}))?;
            hits.write_all(b"\n")?;
        }
        if i % 50 == 49 {
            csv.flush()?;
            eprintln!("{name}: {} queries after {:?}", i + 1, started.elapsed());
        }
    }
    csv.flush()?;
    hits.flush()?;
    eprintln!("{name}: done in {:?}", started.elapsed());
    Ok(())
}

/// One run: the outcome and the client's time, or `None` when the approach has no answer for
/// that scope.
async fn one(ctx: &Ctx, approach: &str, q: &str, project: Option<&str>) -> Result<Option<(Outcome, core::time::Duration)>> {
    let started = Instant::now();
    let out = match approach {
        "0" => search::store_search(ctx, q, project).await?,
        "0r" => search::per_word(ctx, q, project, false).await?,
        "D1" => search::per_word(ctx, q, project, true).await?,
        "D13" => search::concurrent(ctx, q, project).await?,
        "D12" => search::rarest_first(ctx, q, project, false).await?,
        "D123" => search::rarest_first(ctx, q, project, true).await?,
        "A75" => search::a_top(ctx, "st", q, project, false, K).await?,
        "A30" => search::a_top(ctx, "st_b3", q, project, false, K).await?,
        "At2" => search::a_top(ctx, "st_t2", q, project, false, K).await?,
        "Af" => {
            if project.is_none() {
                return Ok(None);
            }
            search::a_top(ctx, "st", q, project, true, K).await?
        }
        "R" => {
            let idx = ctx.mem.as_ref().unwrap();
            let words = ctx.words(q);
            Outcome {
                hits: idx.search(&ctx.analyzer, &words, project, K),
                ..Outcome::default()
            }
        }
        b if b.starts_with("BR") => {
            // B's answer, for its quality only: A's top M from the server, re-ranked by today's
            // exact scores, which the in-memory index gives (the server's `id IN` re-score is
            // timed by `B`, on a subset). Its time is not B's.
            let (field, m) = b[2..].split_once('-').unwrap();
            let field = match field {
                "75" => "st",
                "30" => "st_b3",
                "t2" => "st_t2",
                _ => bail!("BR field {field}"),
            };
            let top = search::a_top(ctx, field, q, project, false, m.parse()?).await?;
            let idx = ctx.mem.as_ref().unwrap();
            let words = ctx.words(q);
            let exact: std::collections::HashMap<search::Id, f64> =
                idx.search(&ctx.analyzer, &words, project, usize::MAX).into_iter().collect();
            let mut hits: Vec<(search::Id, f64)> =
                top.hits.into_iter().filter_map(|(id, _)| exact.get(&id).map(|s| (id, *s))).collect();
            search::sort_hits(&mut hits);
            hits.truncate(K);
            Outcome { hits, ..top }
        }
        b if b.starts_with('B') => {
            // B<75|30|t2>-<M>
            let (field, m) = b[1..].split_once('-').unwrap();
            let field = match field {
                "75" => "st",
                "30" => "st_b3",
                "t2" => "st_t2",
                _ => bail!("B field {field}"),
            };
            search::b_rerank(ctx, field, q, project, m.parse()?).await?
        }
        c if c.starts_with('C') => {
            if project.is_some() {
                return Ok(None);
            }
            search::c_union(ctx, q, c[1..].parse()?).await?
        }
        other => bail!("unknown approach {other}"),
    };
    Ok(Some((out, started.elapsed())))
}

/// The share of the last 10 s in which some task waited on I/O (`/proc/pressure/io`), the
/// disk contention a run saw.
fn io_some() -> String {
    std::fs::read_to_string("/proc/pressure/io")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("some"))
                .and_then(|l| l.split_whitespace().find_map(|f| f.strip_prefix("avg10=").map(str::to_owned)))
        })
        .unwrap_or_default()
}

pub fn rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}
