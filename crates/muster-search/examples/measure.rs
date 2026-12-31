//! Measures the index on exported text (GitHub #455; docs/search-index.md, "Measured"): the
//! build, searches alone and several at once, single writes, and the memory a task with a lot
//! of notes takes to index. The text is JSON lines, as `docs/spikes/s7/export.py` writes them:
//! `{"t": [project, number, title, body]}` for a task, `{"n": [project, number, body]}` for a
//! note, a project's tasks before its notes.
//!
//! ```text
//! measure build ROOT TEXT.jsonl
//! measure query ROOT [--project P] [--limit N] [--reps R] [--threads T] QUERY...
//! measure titles ROOT --projects P --tasks T
//! measure similar ROOT --project P [--reps R] TITLE...
//! measure write ROOT [--n N]
//! measure notes ROOT --mib M
//! ```
//!
//! Each prints one JSON line per result, with the process's memory from `/proc/self/status`.

use core::num::NonZeroU32;
use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader};
use std::path::Path;
use std::time::Instant;

use muster_core::{ProjectKey, SearchText, TaskId};
use muster_search::{Builder, Opened, SearchIndex, TaskText};
use serde_json::{Value, json};

fn memory() -> Value {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let mut out = serde_json::Map::new();
    for line in status.lines() {
        let mut parts = line.split_whitespace();
        let (Some(key), Some(kb)) = (parts.next(), parts.next()) else {
            continue;
        };
        let key = key.trim_end_matches(':');
        if ["VmRSS", "VmHWM", "RssAnon", "RssFile"].contains(&key) {
            out.insert(format!("{key}_kib"), json!(kb.parse::<u64>().unwrap_or(0)));
        }
    }
    Value::Object(out)
}

fn open(root: &Path) -> SearchIndex {
    match SearchIndex::open(root).expect("open") {
        Opened::Ready(index) => *index,
        Opened::Build(why) => panic!("{why}"),
    }
}

fn task_id(project: &str, number: u64) -> TaskId {
    format!("{project}-{number}").parse().expect("a task id")
}

fn build(root: &Path, text: &Path) {
    let start = Instant::now();
    let mut builder = Builder::start(root).expect("start");
    let mut project = String::new();
    let mut tasks: BTreeMap<u64, TaskText> = BTreeMap::new();
    let (mut notes, mut cut) = (0u64, 0u64);
    let flush = |builder: &mut Builder, tasks: &mut BTreeMap<u64, TaskText>| {
        for task in std::mem::take(tasks).into_values() {
            builder.add(&task).expect("add");
        }
    };
    let file = std::fs::File::open(text).expect("text");
    for line in BufReader::new(file).lines() {
        let line: Value = serde_json::from_str(&line.expect("a line")).expect("json");
        if let Some(t) = line.get("t") {
            let p = t[0].as_str().expect("project");
            if p != project {
                flush(&mut builder, &mut tasks);
                p.clone_into(&mut project);
            }
            let number = t[1].as_u64().expect("number");
            tasks.insert(
                number,
                TaskText::new(
                    task_id(p, number),
                    t[2].as_str().unwrap_or(""),
                    t[3].as_str().unwrap_or(""),
                ),
            );
        } else if let Some(n) = line.get("n")
            && let Some(task) = tasks.get_mut(&n[1].as_u64().expect("number"))
        {
            notes += 1;
            if !task.add_older_note(n[2].as_str().unwrap_or("")) {
                cut += 1;
            }
        }
    }
    flush(&mut builder, &mut tasks);
    let added = start.elapsed().as_secs_f64();
    let tasks = builder.added();
    let index = builder.finish(Some("measure")).expect("finish");
    println!(
        "{}",
        json!({
            "op": "build", "tasks": tasks, "notes": notes, "notes_cut": cut,
            "s_added": added, "s_total": start.elapsed().as_secs_f64(),
            "bytes": index.disk_bytes().expect("size"), "memory": memory(),
        })
    );
}

struct QueryArgs {
    project: Option<ProjectKey>,
    limit: u32,
    reps: usize,
    threads: usize,
    queries: Vec<String>,
}

fn query_args(args: &[String]) -> QueryArgs {
    let mut q = QueryArgs {
        project: None,
        limit: 20,
        reps: 5,
        threads: 1,
        queries: Vec::new(),
    };
    let mut i = 0;
    while i < args.len() {
        let value = || args[i + 1].clone();
        match args[i].as_str() {
            "--project" => q.project = Some(value().parse().expect("a project key")),
            "--limit" => q.limit = value().parse().expect("a limit"),
            "--reps" => q.reps = value().parse().expect("reps"),
            "--threads" => q.threads = value().parse().expect("threads"),
            other => {
                q.queries.push(other.to_owned());
                i += 1;
                continue;
            }
        }
        i += 2;
    }
    q
}

fn query(root: &Path, args: &[String]) {
    let opened = Instant::now();
    let index = open(root);
    println!(
        "{}",
        json!({"op": "open", "ms": opened.elapsed().as_secs_f64() * 1e3, "tasks": index.tasks(), "memory": memory()})
    );
    let a = query_args(args);
    let limit = NonZeroU32::new(a.limit).expect("a limit over 0");
    for q in &a.queries {
        let text = SearchText::new(q.as_str()).expect("search text");
        let run = || {
            let t = Instant::now();
            let hits = index
                .search(a.project.as_ref(), &text, limit)
                .expect("search");
            (t.elapsed().as_secs_f64() * 1e3, hits)
        };
        let mut times = Vec::new();
        let mut last = Vec::new();
        for _ in 0..a.reps {
            if a.threads == 1 {
                let (ms, hits) = run();
                times.push(ms);
                last = hits;
            } else {
                let all: Vec<_> = std::thread::scope(|s| {
                    let handles: Vec<_> = (0..a.threads).map(|_| s.spawn(run)).collect();
                    handles
                        .into_iter()
                        .map(|h| h.join().expect("a thread"))
                        .collect()
                });
                for (ms, hits) in all {
                    times.push(ms);
                    last = hits;
                }
            }
        }
        let first = times[0];
        times.sort_by(f64::total_cmp);
        println!(
            "{}",
            json!({
                "op": "query", "q": q, "scope": a.project.as_ref().map_or("all", ProjectKey::as_str),
                "threads": a.threads, "hits": last.len(),
                "top": last.iter().take(5).map(|h| h.task.to_string()).collect::<Vec<_>>(),
                "ms_first": first, "ms_min": times[0], "ms_med": times[times.len() / 2],
                "ms_max": times[times.len() - 1], "memory": memory(),
            })
        );
    }
}

/// A task's title, as the load seed's titles go: `words` words, most from a small common
/// vocabulary and one in three from a large one.
fn seed_title(random: &mut fastrand::Rng, words: usize) -> String {
    const COMMON: [&str; 24] = [
        "relay", "outage", "radio", "anchor", "lease", "claim", "parser", "buffer", "watchdog",
        "sync", "index", "search", "fix", "test", "docs", "store", "server", "retry", "audit",
        "nits", "follow", "from", "after", "slow",
    ];
    let mut title = String::new();
    for _ in 0..words {
        if random.u32(..3) == 0 {
            letters(26 + random.u32(..50_000), &mut title);
        } else {
            title.push_str(COMMON[random.usize(..COMMON.len())]);
        }
        title.push(' ');
    }
    title
}

/// Builds an index of titles alone (`p1` and on, numbered from 1), for `similar`, whose cost
/// is in the titles.
fn titles(root: &Path, args: &[String]) {
    let arg = |name: &str| -> u32 {
        let at = args.iter().position(|a| a == name).expect(name);
        args[at + 1].parse().expect("a number")
    };
    let start = Instant::now();
    let mut random = fastrand::Rng::with_seed(0x856);
    let mut builder = Builder::start(root).expect("start");
    for project in 1..=arg("--projects") {
        for number in 1..=arg("--tasks") {
            let words = random.usize(4..14);
            let title = seed_title(&mut random, words);
            let task = task_id(&format!("p{project}"), u64::from(number));
            builder.add(&TaskText::new(task, title, "")).expect("add");
        }
    }
    let tasks = builder.added();
    let index = builder.finish(Some("measure")).expect("finish");
    println!(
        "{}",
        json!({
            "op": "titles", "tasks": tasks, "s_total": start.elapsed().as_secs_f64(),
            "bytes": index.disk_bytes().expect("size"),
        })
    );
}

/// What a lookup of similar tasks asks of the index (docs/duplicate-tasks.md): the candidates
/// for each title, then the weights of 51 titles, which stand in for the candidates' own.
fn similar(root: &Path, args: &[String]) {
    let index = open(root);
    let a = query_args(args);
    let project = a.project.expect("--project");
    let mut random = fastrand::Rng::with_seed(0x51);
    let others: Vec<String> = (0..50).map(|_| seed_title(&mut random, 9)).collect();
    for q in &a.queries {
        let title = SearchText::new(q.as_str()).expect("a title");
        let titles: Vec<&str> = core::iter::once(q.as_str())
            .chain(others.iter().map(String::as_str))
            .collect();
        let (mut find, mut weigh, mut found) = (Vec::new(), Vec::new(), 0);
        for _ in 0..a.reps {
            let t = Instant::now();
            let candidates = index
                .title_candidates(&project, &title, muster_core::SIMILAR_CANDIDATES)
                .expect("candidates");
            find.push(t.elapsed().as_secs_f64() * 1e3);
            found = candidates.len();
            let t = Instant::now();
            let weighed = index.weigh(&titles).expect("weights");
            weigh.push(t.elapsed().as_secs_f64() * 1e3);
            assert_eq!(weighed.len(), titles.len());
        }
        let first = find[0];
        find.sort_by(f64::total_cmp);
        weigh.sort_by(f64::total_cmp);
        println!(
            "{}",
            json!({
                "op": "similar", "q": q, "tasks": index.tasks(), "candidates": found,
                "find_ms_first": first, "find_ms_med": find[find.len() / 2],
                "find_ms_max": find[find.len() - 1], "weigh_ms_med": weigh[weigh.len() / 2],
                "weigh_ms_max": weigh[weigh.len() - 1],
            })
        );
    }
}

fn write(root: &Path, args: &[String]) {
    let n: usize = args
        .iter()
        .position(|a| a == "--n")
        .map_or(200, |i| args[i + 1].parse().expect("n"));
    let index = open(root);
    let mut commits = Vec::new();
    let start = Instant::now();
    for k in 0..n {
        let task = task_id(&format!("lt{:02}", 1 + k % 10), 1 + 7 * (k as u64 / 10));
        let mut text = TaskText::new(
            task.clone(),
            format!("the rewritten task {k} in a radio"),
            "the relay outage in a watchdog the radio anchor in a sync",
        );
        text.add_older_note(&format!("note {k} about the parser"));
        text.add_older_note("the first note in a buffer");
        index.replace([&text]).expect("replace");
        let c = Instant::now();
        index.commit(Some("measure")).expect("commit");
        commits.push(c.elapsed().as_secs_f64() * 1e3);
        // The write is seen.
        let seen = index
            .search(
                Some(&task.project),
                &SearchText::new(format!("rewritten {k}")).expect("text"),
                NonZeroU32::MIN,
            )
            .expect("search");
        assert_eq!(seen.first().map(|h| &h.task), Some(&task));
    }
    let total = start.elapsed().as_secs_f64();
    commits.sort_by(f64::total_cmp);
    let at = |percent: usize| commits[(commits.len() - 1) * percent / 100];
    println!(
        "{}",
        json!({
            "op": "write", "n": n, "writes_per_s": f64::from(u32::try_from(n).expect("n")) / total,
            "commit_ms_p50": at(50), "commit_ms_p95": at(95), "commit_ms_max": at(100),
            "bytes": index.disk_bytes().expect("size"), "memory": memory(),
        })
    );
}

/// `n` in letters: base 26, `a` to `z`.
fn letters(mut n: u32, out: &mut String) {
    loop {
        out.push(char::from(b'a' + u8::try_from(n % 26).expect("under 26")));
        n /= 26;
        if n == 0 {
            break;
        }
    }
}

/// About `mib` MiB of text of one kind: `words`, words of letters from a vocabulary of 50,000,
/// as prose has; `distinct`, a new word each time, the most terms text can have; `mixed`, one
/// letter and one digit by turns, the most tokens.
fn sample(kind: &str, mib: usize) -> String {
    let mut random = fastrand::Rng::with_seed(0x455);
    let mut text = String::with_capacity((mib << 20) + 64);
    let mut n = 0;
    while text.len() < mib << 20 {
        match kind {
            "words" => letters(random.u32(..50_000), &mut text),
            "distinct" => letters(n, &mut text),
            _ => text.push_str("a1b2c3d4e5f6g7h8"),
        }
        n += 1;
        text.push(' ');
    }
    text
}

/// Indexes one task with `mib` MiB of text of a `kind` ([`sample`]), as a task whose notes
/// reach a cap of that size would be, and says what that took: the time and the process's
/// memory before and after. The text is the body, which costs what notes do, so that sizes past
/// [`muster_search::NOTES_BYTES`] can be measured too. The field is set directly, since
/// `TaskText::new` cuts a body at the characters search indexes.
fn notes(root: &Path, args: &[String]) {
    let arg = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .map(|i| args[i + 1].clone())
    };
    let mib: usize = arg("--mib").map_or(4, |m| m.parse().expect("mib"));
    let kind = arg("--kind").unwrap_or_else(|| "words".to_owned());
    let index = open(root);
    let body = sample(&kind, mib);
    let before = memory();
    let mut text = TaskText::new(task_id("lt01", 3), "a task with a lot of notes", "");
    text.body = body;
    let t = Instant::now();
    index.replace([&text]).expect("replace");
    index.commit(Some("measure")).expect("commit");
    let ms = t.elapsed().as_secs_f64() * 1e3;
    let after = memory();
    // Counted after, so that the count's own memory isn't measured.
    // Word by word: `terms` reads as far as search indexes only.
    let words = text.body.split_inclusive(' ');
    let terms: usize = words.map(|word| muster_search::terms(word).len()).sum();
    println!(
        "{}",
        json!({
            "op": "notes", "kind": kind, "mib": mib, "terms": terms,
            "ms": ms, "before": before, "after": after,
        })
    );
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let root = || Path::new(&args[2]);
    match args.get(1).map(String::as_str) {
        Some("build") => build(root(), Path::new(&args[3])),
        Some("query") => query(root(), &args[3..]),
        Some("titles") => titles(root(), &args[3..]),
        Some("similar") => similar(root(), &args[3..]),
        Some("write") => write(root(), &args[3..]),
        Some("notes") => notes(root(), &args[3..]),
        _ => eprintln!("measure build|query|titles|similar|write|notes ROOT ..."),
    }
}
