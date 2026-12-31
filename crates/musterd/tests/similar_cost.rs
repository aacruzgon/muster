//! EXPERIMENT, removed before the merge: what a create costs at N4's scale with and without the
//! lookup of similar tasks, and how often the lookup is skipped. It fails on purpose, so that CI
//! shows its figures.

use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, header};
use http_body_util::BodyExt as _;
use jiff::Timestamp;
use muster_core::{TaskText, Versionstamp};
use muster_search::Builder;
use muster_store::{ConnectOptions, Connection, Credentials, Password, migrate};
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};
use musterd::auth::{Auth, FixedPeers, MachineTokens, TokenHash, UserId};
use musterd::config::Config;
use musterd::{AppState, Backoff, router, start_store};
use serde_json::{Value, json};
use tower::ServiceExt as _;

const PROJECTS: u32 = 50;
const PER_PROJECT: u32 = 10_000;
const BATCH: u32 = 250;

fn as_user(server: &ScratchServer, login: &Login) -> ConnectOptions {
    muster_testkit::surreal::patient(ConnectOptions::new(
        format!("ws://{}", server.address()),
        NAMESPACE,
        DATABASE,
        Credentials::Database {
            username: login.username.clone(),
            password: Password::new(login.password.clone()),
        },
    ))
}

/// Numbers that look random (splitmix64), the same each run.
struct Rng(u64);

impl Rng {
    fn below(&mut self, from: u32, to: u32) -> u32 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        from + u32::try_from(z % u64::from(to - from)).unwrap()
    }
}

fn title(random: &mut Rng) -> String {
    const COMMON: [&str; 24] = [
        "relay", "outage", "radio", "anchor", "lease", "claim", "parser", "buffer", "watchdog",
        "sync", "index", "search", "fix", "test", "docs", "store", "server", "retry", "audit",
        "nits", "follow", "from", "after", "slow",
    ];
    let mut title = String::new();
    for _ in 0..random.below(4, 14) {
        if random.below(0, 3) == 0 {
            let mut n = 26 + random.below(0, 50_000);
            while n > 0 {
                title.push(char::from(b'a' + u8::try_from(n % 26).unwrap()));
                n /= 26;
            }
        } else {
            title.push_str(COMMON[random.below(0, 24) as usize]);
        }
        title.push(' ');
    }
    title.trim_end().to_owned()
}

async fn send(app: &Router, path: &str, key: Option<String>, body: Value) -> (u16, Vec<u8>) {
    let mut request = Request::builder()
        .method(if key.is_some() { "POST" } else { "GET" })
        .uri(path)
        .header(header::AUTHORIZATION, "Bearer mac-token")
        .header("muster-agent", "mac:w1");
    if let Some(key) = key {
        request = request.header("idempotency-key", format!("\"{key}\""));
    }
    let mut request = request.body(Body::from(body.to_string())).unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, 40000))));
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, bytes.to_vec())
}

fn figures(name: &str, times: &mut [f64], out: &mut String) {
    times.sort_by(f64::total_cmp);
    let at = |percent: usize| times[(times.len() - 1) * percent / 100];
    writeln!(
        out,
        "{name}: n={} p50={:.1} p95={:.1} p99={:.1} max={:.1} ms",
        times.len(),
        at(50),
        at(95),
        at(99),
        at(100)
    )
    .unwrap();
}

async fn lookups(app: &Router) -> String {
    let (_, bytes) = send(app, "/metrics", None, Value::Null).await;
    String::from_utf8(bytes)
        .unwrap()
        .lines()
        .filter(|l| {
            l.starts_with("muster_similar_lookups_total")
                || (l.contains("_heads") || l.contains("duplicate_targets"))
                    && (l.contains("_sum") || l.contains("_count"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[expect(clippy::too_many_lines, reason = "an experiment")]
async fn a_create_at_n4_with_and_without_the_lookup() {
    let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
        return;
    };
    let server = Arc::new(server);
    let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    let mut out = String::from("\n");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("search");
    let mut builder = Builder::start(&root).unwrap();
    let started = Instant::now();
    let mut loads = tokio::task::JoinSet::new();
    for p in 0..PROJECTS {
        let mut random = Rng(u64::from(p) + 1);
        let titles: Vec<String> = (0..PER_PROJECT).map(|_| title(&mut random)).collect();
        for (n, title) in (1..).zip(&titles) {
            let id = format!("p{p}-{n}").parse().unwrap();
            builder.add(&TaskText::new(id, title.as_str(), "")).unwrap();
        }
        if loads.len() == 4 {
            loads.join_next().await.unwrap().unwrap();
        }
        let server = Arc::clone(&server);
        loads.spawn(async move {
            server
                .sql(&format!(
                    "CREATE project:p{p} SET name = 'p{p}', next_number = {};",
                    PER_PROJECT + 1
                ))
                .await
                .unwrap();
            for first in (0..PER_PROJECT).step_by(BATCH as usize) {
                let rows: Vec<String> = (first..first + BATCH)
                    .map(|i| {
                        format!(
                            "{{ id: ['p{p}', {}], project: project:p{p}, title: '{}' }}",
                            i + 1,
                            titles[i as usize]
                        )
                    })
                    .collect();
                let sql = format!("INSERT IGNORE INTO task [{}] RETURN NONE;", rows.join(", "));
                let mut tries = 0;
                while let Err(e) = server.sql(&sql).await {
                    tries += 1;
                    assert!(tries < 10, "{e}");
                }
            }
        });
    }
    while let Some(done) = loads.join_next().await {
        done.unwrap();
    }
    writeln!(out, "loaded in {:?}", started.elapsed()).unwrap();
    // Past the keeper's overlap, so that it reads none of the load from the feed.
    tokio::time::sleep(Duration::from_secs(8)).await;
    let now = Versionstamp::at(Timestamp::now()).unwrap().get();
    let mark = json!({"cursor": now, "built": now}).to_string();
    drop(builder.finish(Some(&mark)).unwrap());

    let backoff = Backoff {
        first: Duration::from_millis(50),
        max: Duration::from_millis(200),
    };
    let store = start_store(as_user(&server, server.musterd().unwrap()), backoff)
        .await
        .unwrap();
    let store = Arc::new(store);
    let app = |extra: String| {
        let text = format!(
            "{extra}bind = \"127.0.0.1:7070\"\nallowed_peers = [\"host-b\"]\n\
             machine_tokens = \"{0}/tokens.toml\"\ndatabase_url = \"ws://{1}\"\n\
             database_user = \"musterd\"\nnotifier_cursor = \"{0}/cursor\"\n",
            dir.path().display(),
            server.address(),
        );
        let config = Config::parse(&text, Path::new("musterd.toml"), None).unwrap();
        let peers = FixedPeers::new().with(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            "host-b",
            Some(UserId(1001)),
        );
        let tokens = MachineTokens::new([("mac".parse().unwrap(), TokenHash::of("mac-token"))]);
        let auth = Arc::new(Auth::for_config(peers, &config, Arc::new(tokens)));
        let state = AppState::new(Arc::clone(&store), config);
        (router(state.clone(), auth), state)
    };
    let (without, _off) = app(String::new());
    let (with, state) = app(format!("search_index = \"{}\"\n", root.display()));
    let started = Instant::now();
    drop(tokio::spawn(musterd::search_index::run(state.clone())));
    let index = tokio::time::timeout(Duration::from_mins(20), state.search().wait_ready())
        .await
        .expect("ready")
        .unwrap();
    writeln!(
        out,
        "index of {} tasks ready in {:?}",
        index.tasks(),
        started.elapsed()
    )
    .unwrap();

    let mut random = Rng(0x856);
    let mut times = [Vec::new(), Vec::new(), Vec::new()];
    let mut named = 0;
    let mut parts = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    for n in 0..900 {
        let arm = n % 3;
        let project = format!("p{}", random.below(0, PROJECTS));
        let body = json!({"project": project, "title": title(&mut random)});
        // Arm 1: every write before is in the index. Arm 2: the write just before isn't.
        if arm == 1 {
            let _ = state.search().fresh().await;
            // The parts of a lookup, each alone.
            let since = |t: Instant| t.elapsed().as_secs_f64() * 1e3;
            let t = Instant::now();
            let index = state.search().fresh().await.unwrap();
            parts[0].push(since(t));
            let new = title(&mut random);
            let text = muster_core::SearchText::new(new.as_str()).unwrap();
            let t = Instant::now();
            let found = index
                .title_candidates(&project.parse().unwrap(), &text, 50)
                .unwrap();
            parts[1].push(since(t));
            let t = Instant::now();
            let heads = muster_store::Store::task_heads(&*store, &found)
                .await
                .unwrap();
            parts[2].push(since(t));
            let titles: Vec<&str> = heads.iter().map(|h| h.title.as_str()).collect();
            let t = Instant::now();
            assert_eq!(index.weigh(&titles).unwrap().len(), titles.len());
            parts[3].push(since(t));
        }
        if arm == 2 {
            let before = json!({"project": project, "title": title(&mut random)});
            let (status, _) = send(&with, "/v1/tasks", Some(format!("b{n}")), before).await;
            assert_eq!(status, 201);
        }
        let app = if arm == 0 { &without } else { &with };
        let t = Instant::now();
        let (status, bytes) = send(app, "/v1/tasks", Some(format!("a{n}")), body).await;
        times[arm].push(t.elapsed().as_secs_f64() * 1e3);
        assert_eq!(status, 201, "{}", String::from_utf8_lossy(&bytes));
        let answer: Value = serde_json::from_slice(&bytes).unwrap();
        named += usize::from(answer.get("similar").is_some());
    }
    figures("no lookup", &mut times[0], &mut out);
    figures("lookup, index up to date", &mut times[1], &mut out);
    figures("lookup, a write just before", &mut times[2], &mut out);
    for (name, part) in ["fresh", "candidates", "heads", "weigh"]
        .iter()
        .zip(&mut parts)
    {
        figures(&format!("  part: {name}"), part, &mut out);
    }
    writeln!(
        out,
        "named in {named} of 600 answers\n{}",
        lookups(&with).await
    )
    .unwrap();

    // Eight agents at once, each in a project of its own.
    for (name, app) in [("no lookup", &without), ("lookup", &with)] {
        let mut agents = tokio::task::JoinSet::new();
        for a in 0..8_u32 {
            let app = app.clone();
            agents.spawn(async move {
                let mut random = Rng(u64::from(a) + 900);
                let mut times = Vec::new();
                for n in 0..50 {
                    let body = json!({"project": format!("p{a}"), "title": title(&mut random)});
                    let key = Some(format!("c-{name}-{a}-{n}").replace(' ', "-"));
                    let t = Instant::now();
                    let (status, _) = send(&app, "/v1/tasks", key, body).await;
                    times.push(t.elapsed().as_secs_f64() * 1e3);
                    assert_eq!(status, 201);
                }
                times
            });
        }
        let mut all = Vec::new();
        while let Some(done) = agents.join_next().await {
            all.extend(done.unwrap());
        }
        figures(&format!("8 at once, {name}"), &mut all, &mut out);
    }
    writeln!(out, "{}", lookups(&with).await).unwrap();
    panic!("FIGURES{out}");
}
