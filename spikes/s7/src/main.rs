//! Spike S7: search performance at N4's scale. See `docs/spikes/s7-search.md` and `run.sh`.


use anyhow::{Result, bail};
use s7::{bench, checks, corpus, env, load, queries, writes};

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize| args.get(i).map(String::as_str);
    match arg(0) {
        Some("gen-syn") => corpus::synthetic(),
        Some("gen-real") => corpus::realistic(&env::data_dir().join("gh")),
        Some("setup") => load::setup().await,
        Some("load") => {
            load::load(arg(1).unwrap_or("syn"), arg(2).map_or(Ok(4), str::parse)?).await
        }
        Some("queries") => queries::generate(arg(1).unwrap_or("syn")),
        Some("bench") => bench::run(arg(1).unwrap(), arg(2).unwrap(), arg(3).unwrap_or("warm"), arg(4)).await,
        Some("checks") => checks::run(arg(1).unwrap_or("syn")).await,
        Some("writes") => writes::cost(arg(1).map_or(Ok(200), str::parse)?).await,
        Some("lag") => writes::lag(arg(1).map_or(Ok(2000), str::parse)?).await,
        Some("memory") => writes::memory_run(arg(1).map_or(Ok(35), str::parse)?).await,
        Some("compaction") => {
            let db = env::musterd().await?;
            let info = load::wait_compaction(&db).await?;
            println!("{}", serde_json::to_string_pretty(&info)?);
            Ok(())
        }
        Some("sql") => {
            let db = env::root().await?;
            db.use_ns(env::NAMESPACE).use_db(env::DATABASE).await?;
            let mut res = db.query(arg(1).unwrap_or("INFO FOR DB")).await?;
            for i in 0..res.num_statements() {
                let v: surrealdb::types::Value = res.take(i)?;
                println!("{}", v.into_json_value());
            }
            Ok(())
        }
        other => bail!("unknown command {other:?}"),
    }
}
