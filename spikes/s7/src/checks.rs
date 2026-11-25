//! The research's checks, on the loaded corpus:
//!
//! 1. `EXPLAIN` of every top-k statement shape shows `topk_pushdown: score`, and the shapes
//!    that should lose it don't show it.
//! 2. (compaction: `load::wait_compaction`, run before every pass.)
//! 3. Every timed statement is a `SELECT` (by construction; listed here).
//! 4. (RSS: `sample_rss.sh`.)
//! 5. #7471: a multi-word `@@` left in a `Filter` (`AND project = ...`, `id IN $ids AND ...`)
//!    still needs every word: each row it returns holds every word, by the corpus's text.
//!
//! And the tie order: a pushed-down `ORDER BY s DESC, id.id LIMIT k` gives exactly the first
//! k of a full sort by (score desc, id asc), compared on the real query set, and on a crafted
//! table of identical rows whose array ids order numbers as numbers.

use std::collections::BTreeSet;

use anyhow::Result;
use serde_json::{Value as Json, json};
use surrealdb::types::{SurrealValue, Value};

use crate::corpus;
use crate::search::{self, Ctx, Id, id_of, record, sort_hits};
use crate::text::Analyzer;

async fn explain(ctx: &Ctx, sql: &str, binds: Vec<(&'static str, Value)>) -> Result<String> {
    let mut q = ctx.db.query(format!("{sql} EXPLAIN"));
    for b in binds {
        q = q.bind(b);
    }
    let mut res = q.await?;
    let v: Value = res.take(0)?;
    Ok(v.into_json_value().to_string())
}

pub async fn run(corpus_name: &str) -> Result<()> {
    let ctx = Ctx::open(1).await?;
    let queries = crate::queries::read(corpus_name)?;
    let docs = corpus::read(corpus_name)?;
    let an = Analyzer::default();
    let mut report = serde_json::Map::new();

    // 1. Plans.
    let q2 = queries.iter().find(|q| q.words == 2).unwrap();
    let text = q2.text.clone();
    let word = text.split_whitespace().next().unwrap().to_owned();
    let p = q2.project.clone();
    let t = |s: &str| Value::String(s.to_owned());
    let int = |n: i64| Value::Number(surrealdb::types::Number::Int(n));
    let shapes: Vec<(&str, String, Vec<(&'static str, Value)>, bool)> = vec![
        ("A75 across", search::a_sql("st", false, 20), vec![("text", t(&text))], true),
        ("A30 across", search::a_sql("st_b3", false, 20), vec![("text", t(&text))], true),
        ("At2 across", search::a_sql("st_t2", false, 20), vec![("text", t(&text))], true),
        (
            "A75 within, token",
            search::a_sql("st", false, 20),
            vec![("text", t(&format!("{} {text}", corpus::project_token(&p))))],
            true,
        ),
        (
            "Af within, AND project",
            search::a_sql("st", true, 20),
            vec![
                ("text", t(&text)),
                ("project", Value::RecordId(surrealdb::types::RecordId::new("project", p.clone()))),
            ],
            false,
        ),
        (
            "A75 ORDER BY s DESC, id (no id.id)",
            "SELECT id, search::score(1) AS s FROM task WHERE st @1@ $text ORDER BY s DESC, id LIMIT 20".to_owned(),
            vec![("text", t(&text))],
            false,
        ),
        (
            "C union, title OR body",
            "SELECT id, search::score(1) + search::score(2) AS s FROM task WHERE title @1@ $w OR body @2@ $w ORDER BY s DESC, id.id LIMIT 200".to_owned(),
            vec![("w", t(&word))],
            true,
        ),
        (
            "C notes top M",
            "SELECT task AS id, search::score(1) AS s FROM note WHERE body @1@ $w ORDER BY s DESC LIMIT 200".to_owned(),
            vec![("w", t(&word))],
            true,
        ),
        (
            "A75 ORDER BY s DESC, id.id (keeps pushdown, orders no ties)",
            "SELECT id, search::score(1) AS s FROM task WHERE st @1@ $text ORDER BY s DESC, id.id LIMIT 20".to_owned(),
            vec![("text", t(&text))],
            true,
        ),
        (
            "A75 with a bound LIMIT $limit",
            "SELECT id, search::score(1) AS s FROM task WHERE st @1@ $text ORDER BY s DESC, id.id LIMIT $limit".to_owned(),
            vec![("text", t(&text)), ("limit", int(20))],
            false,
        ),
        (
            "0 today's title statement (no limit)",
            "SELECT id AS found, search::score(1) AS score FROM task WHERE title @1@ $word".to_owned(),
            vec![("word", t(&word))],
            false,
        ),
        (
            "B/D re-score, id IN",
            "SELECT VALUE [id, search::score(1)] FROM task WHERE id IN $ids AND title @1@ $word".to_owned(),
            vec![("ids", Value::Array(vec![Value::RecordId(record(&(p.clone(), 1)))].into())), ("word", t(&word))],
            false,
        ),
        (
            "B/D re-score notes, task IN",
            "SELECT VALUE [task, search::score(1)] FROM note WHERE task IN $ids AND body @1@ $word".to_owned(),
            vec![("ids", Value::Array(vec![Value::RecordId(record(&(p.clone(), 1)))].into())), ("word", t(&word))],
            false,
        ),
    ];
    let mut plans = Vec::new();
    for (name, sql, binds, want) in shapes {
        let plan = explain(&ctx, &sql, binds).await?;
        let has = plan.contains("topk_pushdown");
        eprintln!("{name}: pushdown {has} (expected {want})\n  {}", &plan[..plan.len().min(600)]);
        plans.push(json!({"shape": name, "sql": sql, "pushdown": has, "expected": want, "plan": plan}));
    }
    report.insert("plans".into(), Json::Array(plans));

    // 5. #7471: multi-word `@@` in a Filter needs every word.
    let holds = |id: &Id, words: &[String]| -> bool {
        let d = &docs[corpus_index(id)];
        let mut terms = Vec::new();
        for text in [&d.title, &d.body].into_iter().chain(d.notes.iter()) {
            an.terms(text, &mut terms);
        }
        let set: BTreeSet<String> = terms.into_iter().collect();
        words.iter().all(|w| set.contains(&an.stem(w)))
    };
    let mut filtered_rows = 0;
    let mut bad = 0;
    for q in queries.iter().filter(|q| q.words >= 2).take(60) {
        let words = ctx.words(&q.text);
        let mut res = ctx
            .db
            .query("SELECT VALUE id FROM task WHERE st @1@ $text AND project = $project")
            .bind(("text", q.text.clone()))
            .bind(("project", surrealdb::types::RecordId::new("project", q.project.clone())))
            .await?;
        let ids: Vec<surrealdb::types::RecordId> = res.take(0)?;
        for r in &ids {
            filtered_rows += 1;
            if !holds(&id_of(r)?, &words) {
                bad += 1;
            }
        }
        // And with `id IN`, over the first 200 tasks of the project.
        let some: Vec<Value> = (1..=200).map(|n| Value::RecordId(record(&(q.project.clone(), n)))).collect();
        let mut res = ctx
            .db
            .query("SELECT VALUE id FROM task WHERE id IN $ids AND st @1@ $text")
            .bind(("ids", Value::Array(some.into())))
            .bind(("text", q.text.clone()))
            .await?;
        let ids: Vec<surrealdb::types::RecordId> = res.take(0)?;
        for r in &ids {
            filtered_rows += 1;
            if !holds(&id_of(r)?, &words) {
                bad += 1;
            }
        }
    }
    eprintln!("#7471: {filtered_rows} rows from a Filter, {bad} lacking a word");
    report.insert("issue_7471".into(), json!({"rows": filtered_rows, "lacking_a_word": bad}));

    // Tie order on the real queries: the pushed-down top 20 against a full sort.
    let mut compared = 0;
    let mut differ = Vec::new();
    let mut with_ties = 0;
    for (i, q) in queries.iter().enumerate().step_by(6) {
        // A query with many hits is compared on `st` only, one in three: its full answer is up
        // to 500,000 rows.
        let few = q.df.iter().copied().fold(1.0, f64::min) <= 0.1;
        let fields: &[&str] = if few {
            &["st", "st_b3", "st_t2"]
        } else if i % 18 == 0 {
            &["st"]
        } else {
            &[]
        };
        for &field in fields {
            let top = search::a_top(&ctx, field, &q.text, None, false, search::K).await?;
            let mut res = ctx
                .db
                .query(format!("SELECT VALUE [id, search::score(1)] FROM task WHERE {field} @1@ $text"))
                .bind(("text", ctx.words(&q.text).join(" ")))
                .await?;
            let all: Vec<(surrealdb::types::RecordId, f64)> = res.take(0)?;
            let mut all: Vec<(Id, f64)> = all.iter().map(|(r, s)| Ok((id_of(r)?, *s))).collect::<Result<_>>()?;
            sort_hits(&mut all);
            let n = all.len().min(search::K);
            if n > 0 && n < all.len() && (all[n - 1].1 - all[n].1).abs() == 0.0 {
                with_ties += 1;
            }
            let want: Vec<&Id> = all[..n].iter().map(|h| &h.0).collect();
            let got: Vec<&Id> = top.hits.iter().map(|h| &h.0).collect();
            compared += 1;
            eprintln!("tie check {compared}: q{} {field}, {} hits", q.id, all.len());
            if want != got {
                differ.push(json!({"qid": q.id, "field": field, "want": want, "got": got}));
            }
        }
    }
    eprintln!(
        "pushdown top 20 vs full sort: {compared} compared, {} differ, {with_ties} with a tie across the cut",
        differ.len()
    );
    report.insert(
        "topk_vs_full_sort".into(),
        json!({"compared": compared, "differ": differ, "tie_across_cut": with_ties}),
    );

    report.insert("crafted_ties".into(), crafted_ties().await?);

    let path = crate::env::results_dir().join(format!("{corpus_name}-checks.json"));
    std::fs::write(&path, serde_json::to_string_pretty(&Json::Object(report))?)?;
    eprintln!("written {}", path.display());
    Ok(())
}

/// Corpus files hold the tasks in project then number order, 10,000 a project.
pub fn corpus_index(id: &Id) -> usize {
    let p: usize = id.0[1..].parse().unwrap();
    p * corpus::PER_PROJECT as usize + id.1 as usize - 1
}

/// A crafted table in a database of its own: 60 identical rows, ids over projects `p1`, `p2`
/// and `p10` and numbers 1 to 20, written in a shuffled order, so every score ties and only the
/// tie-break orders them. `LIMIT k` for several k must give the k smallest ids, numbers as
/// numbers. Tried with `id.id` and with the stored `project, number`.
async fn crafted_ties() -> Result<Json> {
    let root = crate::env::root().await?;
    root.query("USE NS muster; DEFINE DATABASE IF NOT EXISTS s7ties; USE DB s7ties; \
        DEFINE ANALYZER IF NOT EXISTS words TOKENIZERS blank, class FILTERS lowercase, snowball(english); \
        DEFINE TABLE IF NOT EXISTS t SCHEMALESS; \
        DEFINE INDEX IF NOT EXISTS t_st ON t FIELDS st FULLTEXT ANALYZER words BM25;")
        .await?
        .check()?;
    root.use_ns("muster").use_db("s7ties").await?;
    let mut ids: Vec<Id> = Vec::new();
    for p in ["p1", "p2", "p10"] {
        for n in 1..=20 {
            ids.push((p.to_owned(), n));
        }
    }
    let mut rng = fastrand::Rng::with_seed(7);
    let mut order = ids.clone();
    rng.shuffle(&mut order);
    root.query("DELETE t").await?;
    for id in &order {
        root.query("CREATE type::record('t', [$p, $n]) SET project = type::record('project', $p), number = $n, st = ['alpha beta', 'gamma']")
            .bind(("p", id.0.clone()))
            .bind(("n", i64::from(id.1)))
            .await?
            .check()?;
    }
    // Let the index compact, so the pushed-down path (not the uncompacted one) is the one tried.
    tokio::time::sleep(core::time::Duration::from_secs(12)).await;
    ids.sort();
    let mut out = serde_json::Map::new();
    for tie in ["id.id", "project, number"] {
        let mut results = Vec::new();
        let mut all_ok = true;
        for k in [1usize, 5, 19, 20, 21, 40, 60] {
            let mut res = root
                .query(format!("SELECT id, search::score(1) AS s FROM t WHERE st @1@ 'alpha beta' ORDER BY s DESC, {tie} LIMIT {k}"))
                .await?;
            #[derive(SurrealValue)]
            struct Row {
                id: surrealdb::types::RecordId,
            }
            let rows: Vec<Row> = res.take(0)?;
            let got: Vec<Id> = rows
                .iter()
                .map(|r| {
                    let surrealdb::types::RecordIdKey::Array(a) = &r.id.key else { unreachable!() };
                    <(String, u32)>::from_value(Value::Array(a.clone())).unwrap()
                })
                .collect();
            let ok = got == ids[..k];
            all_ok &= ok;
            results.push(json!({"k": k, "ok": ok, "got": got}));
        }
        let mut res = root
            .query(format!("SELECT id, search::score(1) AS s FROM t WHERE st @1@ 'alpha beta' ORDER BY s DESC, {tie} LIMIT 5 EXPLAIN"))
            .await?;
        let plan: Value = res.take(0)?;
        let plan = plan.into_json_value().to_string();
        eprintln!("crafted ties by {tie}: all ok {all_ok}; pushdown {}", plan.contains("topk_pushdown"));
        out.insert(tie.to_owned(), json!({"all_ok": all_ok, "pushdown": plan.contains("topk_pushdown"), "runs": results}));
    }
    root.query("REMOVE DATABASE s7ties").await?;
    Ok(Json::Object(out))
}
