//! Phase 0 spike P0.1, the client half: run against the `scale` database that
//! `sql/seed.surql` fills (50,000 tasks in five projects, 10,000 each).
//!
//! It checks that one project's range scan returns exactly that project's ids,
//! in numeric order with `ORDER BY id`, measures how a plain range scan (no
//! `ORDER BY`) orders the same rows, times both through the SurrealDB Rust SDK,
//! and runs the counter-and-create transaction as one query. `run.sh` starts the
//! server and calls this; see `docs/spikes/P0.1.md`.

use std::error::Error;
use std::time::{Duration, Instant};

use serde::Deserialize;
use surrealdb::Surreal;
use surrealdb::engine::remote::ws::{Client, Ws};
use surrealdb::opt::auth::Root;
use surrealdb::types::SurrealValue;

type Db = Surreal<Client>;
type BoxError = Box<dyn Error + Send + Sync>;

/// The range that `docs/data-model.md` relies on, for project `uwb`.
const IDS: &str = "SELECT VALUE type::string(id) FROM task:['uwb', NONE]..=['uwb', ..]";
const IDS_ORDERED: &str =
    "SELECT VALUE type::string(id) FROM task:['uwb', NONE]..=['uwb', ..] ORDER BY id";
const ROWS: &str = "SELECT * FROM task:['uwb', NONE]..=['uwb', ..]";
const ROWS_ORDERED: &str = "SELECT * FROM task:['uwb', NONE]..=['uwb', ..] ORDER BY id";
const FULL_TABLE: &str = "SELECT * FROM task";

const PER_PROJECT: usize = 10_000;
const TOTAL: usize = 50_000;
const RUNS: usize = 30;
const FULL_RUNS: usize = 10;
const WARMUP: usize = 3;

/// The fields we time. `SELECT *` also returns `id`, which serde ignores.
#[derive(Deserialize, SurrealValue)]
struct TaskRow {
    title: String,
    body: String,
    status: String,
    priority: i64,
}

fn fail(message: impl Into<String>) -> BoxError {
    let message: String = message.into();
    message.into()
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let endpoint = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:18001".to_owned());
    let password = std::env::var("P0_1_PASS").unwrap_or_else(|_| "root-P0.1".to_owned());

    let db = Surreal::new::<Ws>(endpoint.as_str()).await?;
    db.signin(Root {
        username: "root".to_owned(),
        password,
    })
    .await?;
    db.use_ns("muster").use_db("scale").await?;

    // 1. The seed: 50,000 tasks in all.
    let total: Vec<i64> = db
        .query("SELECT VALUE count() FROM task GROUP ALL")
        .await?
        .take(0)?;
    println!("tasks in scale.task: {total:?}");
    if total != [i64::try_from(TOTAL)?] {
        return Err(fail(format!("expected {TOTAL} tasks, found {total:?}")));
    }

    // 2. The ids. Expected: task:['uwb', 1] through task:['uwb', 10000], in order.
    let expected: Vec<String> = (1..=PER_PROJECT)
        .map(|n| format!("task:['uwb', {n}]"))
        .collect();

    let ordered: Vec<String> = db.query(IDS_ORDERED).await?.take(0)?;
    println!(
        "with ORDER BY id: {} rows, first {}, last {}, identical to 1..=10000 in order: {}",
        ordered.len(),
        ordered.first().map_or("-", String::as_str),
        ordered.last().map_or("-", String::as_str),
        ordered == expected
    );
    if ordered != expected {
        return Err(fail(
            "ORDER BY id does not give uwb's ids 1..=10000 in order",
        ));
    }

    // Without ORDER BY the set should still be uwb's, but the order is the
    // interesting part: measure it over several runs instead of assuming it.
    let mut expected_sorted = expected.clone();
    expected_sorted.sort();
    let mut misplaced_per_run = Vec::new();
    for _ in 0..5 {
        let plain: Vec<String> = db.query(IDS).await?.take(0)?;
        let mut plain_sorted = plain.clone();
        plain_sorted.sort();
        if plain_sorted != expected_sorted {
            return Err(fail("the uwb range does not hold exactly uwb's ids"));
        }
        misplaced_per_run.push(
            plain
                .iter()
                .zip(&expected)
                .filter(|(got, want)| got != want)
                .count(),
        );
    }
    println!(
        "without ORDER BY: 5 runs of 10000 rows, each the same set as the expected ids; positions not in id order per run: {misplaced_per_run:?}"
    );

    // 3. Timing. Warm-up runs are dropped; each run must return every row.
    let ordered_rows = time_query(&db, ROWS_ORDERED, PER_PROJECT, RUNS).await?;
    report(
        "range scan, uwb, ORDER BY id (SELECT *)",
        PER_PROJECT,
        &ordered_rows,
    );
    let plain_rows = time_query(&db, ROWS, PER_PROJECT, RUNS).await?;
    report(
        "range scan, uwb, no ORDER BY (SELECT *)",
        PER_PROJECT,
        &plain_rows,
    );
    let full = time_query(&db, FULL_TABLE, TOTAL, FULL_RUNS).await?;
    report("full table, all five projects (SELECT *)", TOTAL, &full);

    // 4. The counter and the create in one transaction, sent as one query.
    //    A duplicate id must fail and leave the counter where it was. A good
    //    create must issue the value before the increment.
    let before = next_number(&db).await?;
    let failed = db
        .query(
            "BEGIN TRANSACTION; \
             UPDATE project:uwb SET next_number += 1; \
             CREATE task:['uwb', 17] SET title = 'duplicate'; \
             COMMIT TRANSACTION;",
        )
        .await?;
    let mut failed = failed;
    for (index, error) in failed.take_errors() {
        println!("failing transaction, statement {index}: {error}");
    }
    let after_failure = next_number(&db).await?;
    println!("next_number before the failing transaction: {before}, after: {after_failure}");
    if after_failure != before {
        return Err(fail("a failed transaction changed the counter"));
    }

    let mut issued = db
        .query(
            "BEGIN TRANSACTION; \
             LET $n = (SELECT VALUE next_number FROM project:uwb)[0]; \
             UPDATE project:uwb SET next_number = $n + 1; \
             CREATE type::record('task', ['uwb', $n]) SET title = 'issued'; \
             COMMIT TRANSACTION; \
             RETURN $n;",
        )
        .await?;
    let number: Option<i64> = issued.take(5)?;
    let after_issue = next_number(&db).await?;
    let issued_title: Vec<String> = db
        .query("SELECT VALUE title FROM type::record('task', ['uwb', $n])")
        .bind(("n", number.unwrap_or_default()))
        .await?
        .take(0)?;
    println!(
        "issued number {number:?}; next_number now {after_issue}; task title {issued_title:?}"
    );
    if number != Some(10_001) || after_issue != 10_002 || issued_title != ["issued"] {
        return Err(fail("the issued transaction did not commit as expected"));
    }

    println!("P0.1 client checks passed");
    Ok(())
}

async fn next_number(db: &Db) -> Result<i64, BoxError> {
    let values: Vec<i64> = db
        .query("SELECT VALUE next_number FROM project:uwb")
        .await?
        .take(0)?;
    values
        .first()
        .copied()
        .ok_or_else(|| fail("project:uwb is missing"))
}

/// Runs `sql` `WARMUP + runs` times, checks that each run returns `rows` rows,
/// and returns the durations of the measured runs.
async fn time_query(
    db: &Db,
    sql: &str,
    rows: usize,
    runs: usize,
) -> Result<Vec<Duration>, BoxError> {
    let mut durations = Vec::with_capacity(runs);
    for run in 0..WARMUP + runs {
        let start = Instant::now();
        let result: Vec<TaskRow> = db.query(sql).await?.take(0)?;
        let elapsed = start.elapsed();
        if result.len() != rows {
            return Err(fail(format!(
                "{sql}: expected {rows} rows, got {}",
                result.len()
            )));
        }
        if run >= WARMUP {
            durations.push(elapsed);
        }
    }
    Ok(durations)
}

fn report(label: &str, rows: usize, durations: &[Duration]) {
    let mut sorted = durations.to_vec();
    sorted.sort();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let mean = durations.iter().map(|d| ms(*d)).sum::<f64>() / durations.len() as f64;
    println!(
        "{label}: {rows} rows, {} runs after {WARMUP} warm-up: min {:.1} ms, median {:.1} ms, mean {mean:.1} ms, max {:.1} ms",
        durations.len(),
        ms(sorted[0]),
        ms(sorted[sorted.len() / 2]),
        ms(sorted[sorted.len() - 1]),
    );
}
