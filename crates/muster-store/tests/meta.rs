//! S6's projects, repository mappings, subscriptions and agents against a real `surreal start`
//! (4.0.1) on `surrealkv:`, as `musterd`: every documented behaviour and error. Races with
//! many callers count the store's conflict retries, to show they overlapped; the two-writer
//! races, with their control, are unit tests in `src/meta.rs`.
//!
//! Each test skips, with a message, when there is no `surreal` binary, unless
//! `MUSTER_REQUIRE_SURREAL=1`, and then it fails.

#[path = "support/answered.rs"]
mod answered;
#[path = "support/pause.rs"]
#[expect(dead_code, reason = "only the claim and lifecycle tests count calls")]
mod pause;
#[path = "support/runtime.rs"]
mod runtime;
#[path = "support/s6.rs"]
mod s6;

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::BTreeSet;
use std::sync::Arc;

use answered::answered;
use jiff::{SignedDuration, Timestamp};
use muster_core::{
    Agent, AgentId, AgentKind, ExitCode, InvariantViolation, NoticeKind, Priority, Project,
    ProjectKey, ProjectName, RepoMatch, Subscription, TaskKind, TaskNumber, Title,
};
use muster_store::telemetry::{StoreEvent, with_observer};
use muster_store::{
    AgentReport, AgentScope, ConnectOptions, Missing, NewTask, RequestHash, Store, StoreError,
    SurrealStore, WriteContext, Written,
};
use muster_testkit::surreal::{ScratchServer, Storage};
use pause::Pause;
use runtime::run;
use s6::{ctx, ctx_at, fresh, response, setup, setup_on};
use serde_json::{Value, json};
use tokio::sync::Barrier;

fn key(s: &str) -> ProjectKey {
    s.parse().unwrap()
}

fn agent(s: &str) -> AgentId {
    s.parse().unwrap()
}

fn remote(url: &str) -> RepoMatch {
    RepoMatch::Remote {
        url: url.parse().unwrap(),
    }
}

fn path(machine: &str, path: &str) -> RepoMatch {
    RepoMatch::Path {
        machine: machine.parse().unwrap(),
        path: path.to_owned(),
    }
}

async fn create_project(store: &SurrealStore, k: &str, name: &str) -> Project {
    fresh(
        store
            .create_project(&ctx(), key(k), ProjectName::new(name).unwrap(), &response)
            .await
            .unwrap(),
    )
}

async fn map(store: &SurrealStore, k: &str, repo: RepoMatch) -> Result<Project, StoreError> {
    store
        .map_repo(&ctx(), &key(k), repo, &response)
        .await
        .map(fresh)
}

async fn lookup(store: &SurrealStore, repo: RepoMatch) -> Option<String> {
    match store.project_for_repo(&repo).await {
        Ok(p) => Some(p.key.to_string()),
        Err(StoreError::NotFound(Missing::RepoProject)) => None,
        Err(e) => panic!("{e:?}"),
    }
}

/// The first statement's result of `query`, run as root.
async fn one(server: &ScratchServer, query: &str) -> Value {
    server.sql(query).await.unwrap().swap_remove(0)
}

async fn requests(server: &ScratchServer) -> usize {
    one(server, "SELECT VALUE id FROM request;")
        .await
        .as_array()
        .unwrap()
        .len()
}

// ---------------------------------------------------------------------------------------------
// Projects
// ---------------------------------------------------------------------------------------------

#[test]
fn a_new_project_has_no_repos_and_numbers_its_tasks_from_1() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let before = Timestamp::now();
        let made = create_project(&store, "uwb", "UWB positioning").await;
        let after = Timestamp::now();
        assert_eq!(made.key, key("uwb"));
        assert_eq!(made.name.as_str(), "UWB positioning");
        assert!(made.repos.is_empty(), "{made:?}");
        assert_eq!(made.next_number, TaskNumber::FIRST);
        // The database's clock, the same PC's.
        let slack = SignedDuration::from_secs(1);
        assert!(
            made.created_at >= before - slack && made.created_at <= after + slack,
            "{made:?}"
        );
        assert_eq!(store.project(&key("uwb")).await.unwrap(), made);
        assert_eq!(
            store.projects().await.unwrap(),
            core::slice::from_ref(&made)
        );

        let task = |title: &str| NewTask {
            project: key("uwb"),
            title: Title::new(title).unwrap(),
            body: String::new(),
            kind: TaskKind::Task,
            priority: Priority::DEFAULT,
            labels: BTreeSet::new(),
            acceptance: Vec::new(),
            files: Vec::new(),
            blocks: Vec::new(),
            parent: None,
        };
        for n in 1..=2 {
            let created = fresh(
                store
                    .create_task(&ctx(), task("a task"), &response)
                    .await
                    .unwrap(),
            );
            assert_eq!(created.id.to_string(), format!("uwb-{n}"));
        }
        let now = store.project(&key("uwb")).await.unwrap();
        assert_eq!(now.next_number.get(), 3);
        assert_eq!(now.created_at, made.created_at);
    });
}

#[test]
fn projects_come_in_key_order_and_an_unknown_one_is_not_found() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        assert_eq!(store.projects().await.unwrap(), []);
        let e = store.project(&key("uwb")).await.unwrap_err();
        assert!(
            matches!(&e, StoreError::NotFound(Missing::Project(k)) if *k == key("uwb")),
            "{e:?}"
        );
        for k in ["web", "uwb1", "uwb", "a-c", "ab", "a"] {
            create_project(&store, k, k).await;
        }
        let keys: Vec<String> = store
            .projects()
            .await
            .unwrap()
            .iter()
            .map(|p| p.key.to_string())
            .collect();
        assert_eq!(keys, ["a", "a-c", "ab", "uwb", "uwb1", "web"]);
    });
}

#[test]
fn a_second_create_of_a_key_is_refused_and_a_repeated_request_replays() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let c = ctx();
        let name = ProjectName::new("first").unwrap();
        let made = store
            .create_project(&c, key("uwb"), name.clone(), &response)
            .await
            .unwrap();
        assert!(matches!(made, Written::Fresh(_)), "{made:?}");
        // The same request again: the stored response, and nothing written.
        let again = store
            .create_project(&c, key("uwb"), name.clone(), &response)
            .await
            .unwrap();
        assert_eq!(again, Written::Replayed(response(&())));
        // The same key for another request.
        let mut other = c.clone();
        other.request_hash = RequestHash([9; 32]);
        let e = store
            .create_project(&other, key("web"), name, &response)
            .await
            .unwrap_err();
        assert!(matches!(e, StoreError::KeyReused), "{e:?}");

        let e = store
            .create_project(
                &ctx(),
                key("uwb"),
                ProjectName::new("second").unwrap(),
                &response,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&e, StoreError::ProjectExists(k) if *k == key("uwb")),
            "{e:?}"
        );
        assert_eq!(e.exit_code(), ExitCode::BadInput);
        let all = store.projects().await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].name.as_str(), "first");
        assert_eq!(requests(&server).await, 1, "the refusals stored nothing");
    });
}

// ---------------------------------------------------------------------------------------------
// Repositories
// ---------------------------------------------------------------------------------------------

#[test]
fn a_repository_maps_to_one_project_by_the_remote_rule() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        create_project(&store, "uwb", "uwb").await;
        create_project(&store, "web", "web").await;
        assert_eq!(lookup(&store, remote("github.com/org/repo")).await, None);

        let given = "git@GitHub.com:Org/Repo.git";
        let mapped = map(&store, "uwb", remote(given)).await.unwrap();
        assert_eq!(mapped.repos, [remote(given)]);
        // The text is stored as given.
        assert_eq!(
            one(&server, "SELECT VALUE repos FROM ONLY project:uwb;").await,
            json!([{"by": "remote", "url": given}])
        );

        // Every spelling of it finds it, and is already mapped to it: nothing changes.
        for spelling in [
            "https://github.com/org/repo",
            "ssh://git@github.com:22/ORG/REPO.git/",
            "github.com/org/repo",
        ] {
            assert_eq!(
                lookup(&store, remote(spelling)).await.as_deref(),
                Some("uwb")
            );
            let again = map(&store, "uwb", remote(spelling)).await.unwrap();
            assert_eq!(again, mapped, "{spelling}");
            // And another project can't take it.
            let e = map(&store, "web", remote(spelling)).await.unwrap_err();
            assert!(
                matches!(&e, StoreError::RepoMapped(k) if *k == key("uwb")),
                "{spelling}: {e:?}"
            );
            assert_eq!(e.exit_code(), ExitCode::BadInput);
        }
        assert_eq!(store.project(&key("web")).await.unwrap().repos, []);
        assert_eq!(
            one(&server, "SELECT VALUE repos FROM ONLY project:uwb;").await,
            json!([{"by": "remote", "url": given}])
        );

        // Any other host compares the path's case: two repositories, in two projects.
        map(&store, "uwb", remote("git@git.example.com:Org/Repo"))
            .await
            .unwrap();
        map(&store, "web", remote("git@git.example.com:org/repo"))
            .await
            .unwrap();
        assert_eq!(
            lookup(&store, remote("https://GIT.example.com/Org/Repo.git"))
                .await
                .as_deref(),
            Some("uwb")
        );
        assert_eq!(
            lookup(&store, remote("ssh://git.example.com/org/repo"))
                .await
                .as_deref(),
            Some("web")
        );
        assert_eq!(
            lookup(&store, remote("git.example.com/ORG/repo")).await,
            None
        );
    });
}

#[test]
fn a_path_maps_to_one_project_on_one_machine_compared_exactly() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        create_project(&store, "uwb", "uwb").await;
        create_project(&store, "web", "web").await;
        let here = path("mac", "/Users/me/repo");
        let mapped = map(&store, "uwb", here.clone()).await.unwrap();
        assert_eq!(map(&store, "uwb", here.clone()).await.unwrap(), mapped);
        let e = map(&store, "web", here.clone()).await.unwrap_err();
        assert!(
            matches!(&e, StoreError::RepoMapped(k) if *k == key("uwb")),
            "{e:?}"
        );
        // The same path on another machine, and another spelling on this one, are other
        // repositories.
        for other in [
            path("debian", "/Users/me/repo"),
            path("mac", "/Users/me/repo/"),
            path("mac", "/users/me/repo"),
        ] {
            assert_eq!(lookup(&store, other.clone()).await, None, "{other:?}");
            map(&store, "web", other.clone()).await.unwrap();
            assert_eq!(lookup(&store, other).await.as_deref(), Some("web"));
        }
        assert_eq!(lookup(&store, here).await.as_deref(), Some("uwb"));
        let web = store.project(&key("web")).await.unwrap();
        assert_eq!(web.repos.len(), 3, "in the order mapped: {web:?}");
        assert_eq!(web.repos[0], path("debian", "/Users/me/repo"));
    });
}

#[test]
fn mapping_to_a_missing_project_is_not_found_and_a_refusal_writes_nothing() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let e = map(&store, "uwb", remote("github.com/org/repo"))
            .await
            .unwrap_err();
        assert!(
            matches!(&e, StoreError::NotFound(Missing::Project(k)) if *k == key("uwb")),
            "{e:?}"
        );
        create_project(&store, "uwb", "uwb").await;
        create_project(&store, "web", "web").await;
        map(&store, "uwb", remote("github.com/org/repo"))
            .await
            .unwrap();
        // A missing project is reported even when the repository is mapped elsewhere.
        let e = map(&store, "nope", remote("github.com/org/repo"))
            .await
            .unwrap_err();
        assert!(
            matches!(&e, StoreError::NotFound(Missing::Project(k)) if *k == key("nope")),
            "{e:?}"
        );
        let stored = requests(&server).await;
        let c = ctx();
        let e = store
            .map_repo(&c, &key("web"), remote("github.com/org/repo"), &response)
            .await
            .unwrap_err();
        assert!(matches!(e, StoreError::RepoMapped(_)), "{e:?}");
        assert_eq!(requests(&server).await, stored);
        assert_eq!(
            one(&server, "SELECT VALUE n FROM ONLY counter:repos;").await,
            json!(1),
            "only the mapping that landed bumped the counter"
        );
        // A mapping's response is stored, and replayed.
        let c = ctx();
        let first = store
            .map_repo(&c, &key("web"), remote("github.com/org/web"), &response)
            .await
            .unwrap();
        assert!(matches!(first, Written::Fresh(_)));
        let again = store
            .map_repo(&c, &key("web"), remote("github.com/org/web"), &response)
            .await
            .unwrap();
        assert_eq!(again, Written::Replayed(response(&())));
        assert_eq!(
            store.project(&key("web")).await.unwrap().repos,
            [remote("github.com/org/web")]
        );
    });
}

/// A subscriber that counts the store's "commit conflict; retrying" events.
struct ConflictCounter(Arc<AtomicU64>);

struct Message(bool);

impl tracing::field::Visit for Message {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn core::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}") == "commit conflict; retrying";
        }
    }
}

impl tracing::Subscriber for ConflictCounter {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target().starts_with("muster_store")
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut message = Message(false);
        event.record(&mut message);
        if message.0 {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// The process's count of the store's conflict retries. The one subscriber of this test binary:
/// only `the_racers` reads it.
fn conflicts() -> Arc<AtomicU64> {
    static COUNT: std::sync::OnceLock<Arc<AtomicU64>> = std::sync::OnceLock::new();
    Arc::clone(COUNT.get_or_init(|| {
        let count = Arc::new(AtomicU64::new(0));
        tracing::subscriber::set_global_default(ConflictCounter(Arc::clone(&count))).unwrap();
        count
    }))
}

/// Many callers at once, on connections of their own: rounds of one remote mapped to eight
/// projects, and of one key created eight times. Each round has exactly one winner, and the
/// others are refused naming it (or, past the retries, busy). The store's conflict retries
/// show the calls overlapped.
#[test]
fn racing_mappings_and_creates_each_have_one_winner() {
    const RACERS: usize = 8;
    const ROUNDS: usize = 12;
    let conflicts = conflicts();
    run(move || async move {
        let Some((server, store)) = setup_on(Storage::SurrealKv).await else {
            return;
        };
        let mut stores = Vec::new();
        for n in 0..RACERS {
            create_project(&store, &format!("p{n}"), "p").await;
            stores.push(s6::store_on(&server).await);
        }
        let mapping_before = conflicts.load(Ordering::SeqCst);
        for round in 0..ROUNDS {
            let gate = Arc::new(Barrier::new(RACERS));
            let mut racing = tokio::task::JoinSet::new();
            for (n, store) in stores.iter().cloned().enumerate() {
                let gate = Arc::clone(&gate);
                racing.spawn(async move {
                    let url = if n % 2 == 0 {
                        format!("git@github.com:org/repo{round}.git")
                    } else {
                        format!("https://github.com/Org/Repo{round}")
                    };
                    gate.wait().await;
                    let project = key(&format!("p{n}"));
                    let result = store
                        .map_repo(&ctx(), &project, remote(&url), &response)
                        .await;
                    (project, result)
                });
            }
            let answers = racing.join_all().await;
            let holder = store
                .project_for_repo(&remote(&format!("github.com/org/repo{round}")))
                .await
                .unwrap()
                .key;
            let mut won = 0;
            for (project, answer) in answers {
                match answer {
                    Ok(written) => {
                        won += 1;
                        assert_eq!(fresh(written).key, holder);
                        assert_eq!(project, holder);
                    }
                    Err(StoreError::RepoMapped(by)) => assert_eq!(by, holder),
                    Err(StoreError::Busy) => {}
                    Err(e) => panic!("round {round}: {e:?}"),
                }
            }
            assert_eq!(won, 1, "round {round}");
        }
        let all = store.projects().await.unwrap();
        assert_eq!(
            all.iter().map(|p| p.repos.len()).sum::<usize>(),
            ROUNDS,
            "one mapping a round: {all:?}"
        );
        assert!(
            conflicts.load(Ordering::SeqCst) > mapping_before,
            "no two mappings ever conflicted, so they never overlapped"
        );

        let creating_before = conflicts.load(Ordering::SeqCst);
        for round in 0..ROUNDS {
            let gate = Arc::new(Barrier::new(RACERS));
            let mut racing = tokio::task::JoinSet::new();
            for (n, store) in stores.iter().cloned().enumerate() {
                let gate = Arc::clone(&gate);
                racing.spawn(async move {
                    gate.wait().await;
                    store
                        .create_project(
                            &ctx(),
                            key(&format!("new{round}")),
                            ProjectName::new(format!("racer {n}")).unwrap(),
                            &response,
                        )
                        .await
                });
            }
            let mut won = Vec::new();
            for answer in racing.join_all().await {
                match answer {
                    Ok(written) => won.push(fresh(written)),
                    Err(StoreError::ProjectExists(k)) => {
                        assert_eq!(k, key(&format!("new{round}")));
                    }
                    Err(StoreError::Busy) => {}
                    Err(e) => panic!("round {round}: {e:?}"),
                }
            }
            assert_eq!(won.len(), 1, "round {round}: {won:?}");
            assert_eq!(store.project(&won[0].key).await.unwrap(), won[0]);
        }
        assert!(
            conflicts.load(Ordering::SeqCst) > creating_before,
            "no two creates ever conflicted, so they never overlapped"
        );
    });
}

/// `counter:repos` under a forced race, run after run (`MUSTER_REPO_RACE_RUNS`, 50 by default;
/// the audit ran 500): two spellings of one remote mapped to two projects, each write held
/// after it has read every project's mappings and added its own until the other has too, so
/// the two really overlap in every run. At most one commits, and the other's retry sees it and
/// is refused naming the winner: no run leaves the remote in two projects. A writer may instead
/// be busy, its conflicts outlasting the retry policy when both retries collide again on a
/// loaded machine; it wrote nothing. The racers' calls have a minute, not 2 seconds, so that a
/// hold doesn't end them first. The control, the same race without the bump committing both, is `meta.rs`'s unit test
/// `without_the_counter_overlapping_mappings_both_commit`.
#[test]
fn a_forced_race_of_two_mappings_of_one_remote_leaves_one_every_run() {
    let runs: usize = std::env::var("MUSTER_REPO_RACE_RUNS")
        .ok()
        .map_or(50, |n| n.parse().expect("a number of runs"));
    run(move || async move {
        let Some((server, store)) = setup_on(Storage::SurrealKv).await else {
            return;
        };
        create_project(&store, "aaa", "a").await;
        create_project(&store, "bbb", "b").await;
        let patient = || async {
            let options = ConnectOptions {
                transaction_timeout: core::time::Duration::from_mins(1),
                ..s6::as_user(&server, server.musterd().unwrap())
            };
            SurrealStore::open(options).await.unwrap()
        };
        let racers = [patient().await, patient().await];
        let mut wins = [0_usize; 2];
        let (mut busy, mut no_winner) = (0, 0);
        for n in 0..runs {
            let pauses = [Pause::new(), Pause::new()];
            let spellings = [
                format!("git@github.com:org/race{n}.git"),
                format!("https://github.com/Org/Race{n}"),
            ];
            let mut racing = tokio::task::JoinSet::new();
            for (w, (store, url)) in racers.iter().cloned().zip(spellings).enumerate() {
                let writer = pauses[w].writer();
                racing.spawn(async move {
                    let respond = |p: &Project| {
                        writer.hold();
                        response(p)
                    };
                    let project = key(["aaa", "bbb"][w]);
                    let answer = store
                        .map_repo(&ctx(), &project, remote(&url), &respond)
                        .await;
                    (w, answer)
                });
            }
            // Both transactions must be held before either can commit. Report a writer
            // that returns early before the bounded wait for its pause expires.
            tokio::select! {
                () = async {
                    tokio::join!(pauses[0].reached(), pauses[1].reached());
                } => {}
                result = racing.join_next() => {
                    let (w, answer) = result.expect("two writers spawned").unwrap();
                    panic!("run {n}: writer {w} returned before both writes paused: {answer:?}");
                }
            }
            for pause in &pauses {
                pause.release();
            }
            let mut winner = None;
            let mut refused = None;
            for (w, answer) in racing.join_all().await {
                match answer {
                    Ok(written) => {
                        assert!(winner.is_none(), "run {n}: two winners");
                        winner = Some((w, fresh(written).key));
                    }
                    Err(StoreError::RepoMapped(by)) => refused = Some(by),
                    Err(StoreError::Busy) => busy += 1,
                    Err(e) => panic!("run {n}, writer {w}: {e:?}"),
                }
            }
            if let Some((w, won)) = winner {
                if let Some(by) = refused {
                    assert_eq!(by, won, "run {n}");
                }
                wins[w] += 1;
            } else {
                assert_eq!(refused, None, "run {n}: refused with no winner");
                no_winner += 1;
            }
        }
        let all = store.projects().await.unwrap();
        assert_eq!(
            all.iter().map(|p| p.repos.len()).sum::<usize>(),
            wins[0] + wins[1],
            "one mapping a run that had a winner"
        );
        assert!(
            no_winner * 2 < runs,
            "{no_winner} of {runs} runs had no winner"
        );
        eprintln!(
            "{runs} forced races of two mappings: writer wins {wins:?}, {busy} busy, \
             {no_winner} runs with no winner, none with two"
        );
    });
}

#[test]
fn a_stored_remote_that_isnt_one_is_a_broken_invariant() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        create_project(&store, "bad", "bad").await;
        create_project(&store, "uwb", "uwb").await;
        // Written by hand: a path where a remote should be, beside a good entry.
        server
            .sql(
                "UPDATE project:bad SET repos = [{ by: 'remote', url: '/home/me/repo' }, \
                 { by: 'remote', url: 'github.com/org/good' }];",
            )
            .await
            .unwrap();

        // Every call that returns the project fails as a broken invariant (exit 9); the log
        // names the project and the text.
        let reads = [
            store.project(&key("bad")).await.map(drop),
            store.projects().await.map(drop),
            store
                .project_for_repo(&remote("github.com/org/good"))
                .await
                .map(drop),
            map(&store, "bad", remote("github.com/org/other"))
                .await
                .map(drop),
        ];
        for read in reads {
            let e = read.unwrap_err();
            assert_eq!(e.exit_code(), ExitCode::Internal, "{e:?}");
            assert!(
                matches!(e, StoreError::Invariant(InvariantViolation::StoredRemote)),
                "{e:?}"
            );
        }
        // It matches nothing, so the rest goes on: lookups, and mappings elsewhere, which
        // still see its good entry.
        assert_eq!(lookup(&store, remote("github.com/org/none")).await, None);
        map(&store, "uwb", remote("github.com/org/repo"))
            .await
            .unwrap();
        assert_eq!(
            lookup(&store, remote("github.com/org/repo"))
                .await
                .as_deref(),
            Some("uwb")
        );
        assert_eq!(
            store.project(&key("uwb")).await.unwrap().repos,
            [remote("github.com/org/repo")]
        );
        let e = map(&store, "uwb", remote("github.com/Org/Good"))
            .await
            .unwrap_err();
        assert!(
            matches!(&e, StoreError::RepoMapped(k) if *k == key("bad")),
            "{e:?}"
        );

        // Another entry that isn't a mapping at all is reported as one.
        server
            .sql("UPDATE project:bad SET repos = [{ by: 'path', machine: 'mac' }];")
            .await
            .unwrap();
        let e = store.project(&key("bad")).await.unwrap_err();
        let StoreError::Unavailable(source) = &e else {
            panic!("{e:?}");
        };
        assert_eq!(
            source.to_string(),
            "project bad stores a repository mapping that doesn't decode"
        );
        assert!(source.source().unwrap().to_string().contains("path"));
    });
}

/// A name the schema takes and `ProjectName` refuses fails the reads that return that
/// project, naming it, and no lookup or mapping of another.
#[test]
fn a_stored_name_that_isnt_one_fails_only_the_calls_that_return_its_project() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        create_project(&store, "bad", "bad").await;
        create_project(&store, "uwb", "uwb").await;
        map(&store, "bad", remote("github.com/org/bad"))
            .await
            .unwrap();
        server
            .sql("UPDATE project:bad SET name = '   ';")
            .await
            .unwrap();
        for read in [
            store.project(&key("bad")).await.map(drop),
            store.projects().await.map(drop),
            store
                .project_for_repo(&remote("github.com/org/bad"))
                .await
                .map(drop),
        ] {
            let e = read.unwrap_err();
            let StoreError::Unavailable(source) = &e else {
                panic!("{e:?}");
            };
            assert_eq!(
                source.to_string(),
                "project bad stores a name no project can have"
            );
        }
        map(&store, "uwb", remote("github.com/org/repo"))
            .await
            .unwrap();
        assert_eq!(
            lookup(&store, remote("github.com/org/repo"))
                .await
                .as_deref(),
            Some("uwb")
        );
        let e = map(&store, "uwb", remote("github.com/org/bad"))
            .await
            .unwrap_err();
        assert!(
            matches!(&e, StoreError::RepoMapped(k) if *k == key("bad")),
            "{e:?}"
        );
    });
}

// ---------------------------------------------------------------------------------------------
// Subscriptions
// ---------------------------------------------------------------------------------------------

fn subscription(
    subscriber: &str,
    project: Option<&str>,
    notices: &[NoticeKind],
    expires_at: Option<Timestamp>,
) -> Subscription {
    Subscription {
        agent: agent(subscriber),
        project: project.map(key),
        notices: notices.iter().copied().collect(),
        expires_at,
    }
}

async fn subscribe(store: &SurrealStore, s: &Subscription) {
    let answered = fresh(store.subscribe(&ctx(), s.clone(), &response).await.unwrap());
    assert_eq!(answered, *s);
}

/// `0004_notices.surql` widens the stored `notices` set: `claimed` and `health` are stored and
/// read back, beside the four kinds of the first schema.
#[test]
fn a_subscription_to_claimed_or_health_is_stored() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        create_project(&store, "uwb", "uwb").await;
        let every = subscription(
            "mac:op",
            None,
            &[NoticeKind::Ready, NoticeKind::Claimed, NoticeKind::Health],
            None,
        );
        subscribe(&store, &every).await;
        let four = subscription("mac:op", Some("uwb"), &NoticeKind::DEFAULT, None);
        subscribe(&store, &four).await;
        assert_eq!(
            store.subscriptions(Timestamp::now()).await.unwrap(),
            vec![every, four]
        );
    });
}

#[test]
fn a_subscription_is_one_per_agent_and_project_and_lapses_at_its_expiry() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        create_project(&store, "uwb", "uwb").await;
        let now: Timestamp = "2026-11-24T12:00:00.000000005Z".parse().unwrap();
        let later = now + SignedDuration::from_nanos(1);

        let everywhere = subscription("mac:orch-ad", None, &NoticeKind::DEFAULT, None);
        let here = subscription("mac:orch-ad", Some("uwb"), &[NoticeKind::Ready], None);
        let lapsing = subscription("debian:orch", None, &[NoticeKind::Closed], Some(now));
        let lasting = subscription(
            "debian:orch",
            Some("uwb"),
            &[NoticeKind::Blocked],
            Some(later),
        );
        for s in [&here, &everywhere, &lasting, &lapsing] {
            subscribe(&store, s).await;
        }
        // At `now`, the one that expires then has lapsed; ordered by agent, then project,
        // every-project first.
        assert_eq!(
            store.subscriptions(now).await.unwrap(),
            [lasting.clone(), everywhere.clone(), here.clone()]
        );
        let before = now - SignedDuration::from_nanos(1);
        assert_eq!(
            store.subscriptions(before).await.unwrap(),
            [
                lapsing.clone(),
                lasting.clone(),
                everywhere.clone(),
                here.clone()
            ]
        );
        assert_eq!(
            store.subscriptions(later).await.unwrap(),
            [everywhere.clone(), here.clone()]
        );

        // A second one for an agent and project replaces it whole: no expiry left over,
        // and an expiry added.
        let renewed = subscription("debian:orch", None, &[NoticeKind::Expired], None);
        subscribe(&store, &renewed).await;
        let dated = subscription("mac:orch-ad", None, &[NoticeKind::Ready], Some(later));
        subscribe(&store, &dated).await;
        assert_eq!(
            store.subscriptions(now).await.unwrap(),
            [renewed.clone(), lasting.clone(), dated, here.clone()]
        );
        let ids = one(&server, "SELECT VALUE <string> id FROM subscription;").await;
        assert_eq!(ids.as_array().unwrap().len(), 4, "{ids}");

        // Unsubscribing removes that one only; one that isn't there changes nothing.
        let c = ctx();
        let gone = store
            .unsubscribe(&c, &agent("mac:orch-ad"), None, &response)
            .await
            .unwrap();
        assert_eq!(gone, Written::Fresh(()));
        assert_eq!(
            store.subscriptions(now).await.unwrap(),
            [renewed.clone(), lasting.clone(), here.clone()]
        );
        let again = store
            .unsubscribe(&c, &agent("mac:orch-ad"), None, &response)
            .await
            .unwrap();
        assert_eq!(again, Written::Replayed(response(&())));
        for (address, project) in [
            ("mac:orch-ad", None),
            ("mac:nobody", Some("uwb")),
            ("debian:orch", Some("nope")),
        ] {
            let project = project.map(key);
            fresh(
                store
                    .unsubscribe(&ctx(), &agent(address), project.as_ref(), &response)
                    .await
                    .unwrap(),
            );
        }
        assert_eq!(store.subscriptions(now).await.unwrap().len(), 3);
        fresh(
            store
                .unsubscribe(&ctx(), &agent("mac:orch-ad"), Some(&key("uwb")), &response)
                .await
                .unwrap(),
        );
        assert_eq!(store.subscriptions(now).await.unwrap(), [renewed, lasting]);
    });
}

/// Adding to a subscription keeps its kinds and its end, makes one where there is none or
/// only a lapsed one, and replays like any write.
#[test]
fn a_subscription_is_extended_while_it_is_live_and_made_when_it_isnt() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let uwb = key("uwb");
        let now: Timestamp = "2026-11-24T12:00:00.000000005Z".parse().unwrap();
        let later = now + SignedDuration::from_nanos(1);
        // `ctx_at`'s agent.
        let me = "mac:w-build-3";
        let e = store
            .extend_subscription(
                &ctx_at(now),
                Some(&uwb),
                [NoticeKind::Ready].into(),
                &response,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&e, StoreError::NotFound(Missing::Project(k)) if *k == uwb),
            "{e:?}"
        );
        create_project(&store, "uwb", "uwb").await;
        for project in [None, Some("uwb")] {
            let of = project.map(key);
            let add = |at: Timestamp, kind: NoticeKind| {
                let (store, of) = (&store, of.as_ref());
                async move {
                    fresh(
                        store
                            .extend_subscription(&ctx_at(at), of, [kind].into(), &response)
                            .await
                            .unwrap(),
                    )
                }
            };
            let made = add(now, NoticeKind::Ready).await;
            assert_eq!(made, subscription(me, project, &[NoticeKind::Ready], None));
            subscribe(
                &store,
                &subscription(me, project, &[NoticeKind::Health], Some(later)),
            )
            .await;
            let whole = add(now, NoticeKind::Step).await;
            let both = [NoticeKind::Health, NoticeKind::Step];
            assert_eq!(whole, subscription(me, project, &both, Some(later)));
            assert!(store.subscriptions(now).await.unwrap().contains(&whole));
            // At its end it is none: its kinds and its end are gone.
            let afresh = add(later, NoticeKind::Closed).await;
            assert_eq!(
                afresh,
                subscription(me, project, &[NoticeKind::Closed], None)
            );
            assert!(store.subscriptions(later).await.unwrap().contains(&afresh));
        }
        let c = ctx_at(now);
        let first = store
            .extend_subscription(&c, Some(&uwb), [NoticeKind::Ready].into(), &response)
            .await
            .unwrap();
        assert!(matches!(first, Written::Fresh(_)), "{first:?}");
        let again = store
            .extend_subscription(&c, Some(&uwb), [NoticeKind::Ready].into(), &response)
            .await
            .unwrap();
        assert_eq!(again, Written::Replayed(response(&())));
    });
}

/// Two adds and a replacement of one agent's subscription at the same moment: every add that
/// went after the replacement is kept, both adds are when nothing replaced them, and nothing
/// of the subscription replaced is. Some rounds conflict, which shows the writes overlapped. A
/// write may be busy, and is then sent again ([`answered()`]).
#[test]
fn adds_racing_each_other_and_a_replacement_leave_one_order_of_them() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let conflicts = Arc::new(AtomicU64::new(0));
        let counted = Arc::clone(&conflicts);
        let observer = Arc::new(move |event| {
            if let StoreEvent::Conflict(_) = event {
                counted.fetch_add(1, Ordering::SeqCst);
            }
        });
        let mut busy = 0;
        Box::pin(with_observer(observer, async {
            for round in 0..20 {
                let who = format!("mac:race-{round}");
                let watching = |kinds: &[NoticeKind]| subscription(&who, None, kinds, None);
                let by = || WriteContext {
                    agent: agent(&who),
                    ..ctx()
                };
                subscribe(&store, &watching(&[NoticeKind::Health])).await;
                // The adds alone: both are kept, beside what was there.
                let (first, second) = (by(), by());
                let add = |by, kind: NoticeKind| {
                    store.extend_subscription(by, None, [kind].into(), &response)
                };
                let ((a, a_busy), (b, b_busy)) = tokio::join!(
                    answered(|| add(&first, NoticeKind::Ready)),
                    answered(|| add(&second, NoticeKind::Step)),
                );
                busy += u32::from(a_busy || b_busy);
                let (a, b) = (fresh(a), fresh(b));
                let all = watching(&[NoticeKind::Health, NoticeKind::Ready, NoticeKind::Step]);
                let of = |all: Vec<Subscription>| all.into_iter().find(|s| s.agent == agent(&who));
                assert_eq!(
                    of(store.subscriptions(Timestamp::now()).await.unwrap()),
                    Some(all.clone()),
                    "round {round}: answered {a:?} and {b:?}"
                );
                assert!(a == all || b == all, "round {round}: {a:?} and {b:?}");
                // An add beside a replacement: before it, or after it.
                let (first, second) = (by(), by());
                let replacement = watching(&[NoticeKind::Closed]);
                let ((added, add_busy), (replaced, replace_busy)) = tokio::join!(
                    answered(|| add(&first, NoticeKind::Claimed)),
                    answered(|| store.subscribe(&second, replacement.clone(), &response)),
                );
                busy += u32::from(add_busy || replace_busy);
                let added = fresh(added);
                assert_eq!(fresh(replaced), replacement);
                let left = of(store.subscriptions(Timestamp::now()).await.unwrap()).unwrap();
                let after = watching(&[NoticeKind::Closed, NoticeKind::Claimed]);
                if added == after {
                    assert_eq!(left, after, "round {round}");
                } else {
                    let mut whole = all.clone();
                    whole.notices.insert(NoticeKind::Claimed);
                    assert_eq!((added, left), (whole, replacement), "round {round}");
                }
            }
        }))
        .await;
        assert!(
            conflicts.load(Ordering::SeqCst) > 0,
            "no two writes ever conflicted, so they never overlapped"
        );
        eprintln!("two writes of one subscription: one was busy in {busy} of 40 races");
    });
}

#[test]
fn a_subscription_to_a_missing_project_is_not_found_and_a_request_replays() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let s = subscription("mac:orch-ad", Some("uwb"), &[NoticeKind::Ready], None);
        let e = store
            .subscribe(&ctx(), s.clone(), &response)
            .await
            .unwrap_err();
        assert!(
            matches!(&e, StoreError::NotFound(Missing::Project(k)) if *k == key("uwb")),
            "{e:?}"
        );
        assert_eq!(requests(&server).await, 0);
        assert_eq!(store.subscriptions(Timestamp::now()).await.unwrap(), []);
        create_project(&store, "uwb", "uwb").await;
        let c = ctx();
        let first = store.subscribe(&c, s.clone(), &response).await.unwrap();
        assert_eq!(first, Written::Fresh(s.clone()));
        let again = store.subscribe(&c, s.clone(), &response).await.unwrap();
        assert_eq!(again, Written::Replayed(response(&())));
        // With no notices at all, which the type allows.
        let silent = subscription("mac:quiet", None, &[], None);
        subscribe(&store, &silent).await;
        assert_eq!(
            store.subscriptions(Timestamp::now()).await.unwrap(),
            [s, silent]
        );
    });
}

// ---------------------------------------------------------------------------------------------
// Agents
// ---------------------------------------------------------------------------------------------

fn report<'a>(
    agent: &'a AgentId,
    kind: AgentKind,
    model: Option<&'a str>,
    run: Option<&'a str>,
) -> AgentReport<'a> {
    AgentReport {
        agent,
        kind,
        model,
        // A run is a launcher's: these tests' runs are `muster run`'s.
        launcher: run.map(|_| "muster-run"),
        run,
        orchestrator: None,
    }
}

/// Agent `id`'s record, as root reads it: `null` when there is none.
async fn record_of(server: &ScratchServer, id: &AgentId) -> Value {
    one(
        server,
        &format!(
            "SELECT kind, model, launcher, run, orchestrator, first_seen, last_seen, retired_at \
             FROM ONLY agent:['{}', '{}'];",
            id.machine(),
            id.name()
        ),
    )
    .await
}

fn instant(record: &Value, field: &str) -> Timestamp {
    record[field].as_str().unwrap().parse().unwrap()
}

#[test]
fn an_agent_is_recorded_on_its_first_request_and_refreshed_at_most_every_minute() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = agent("mac:w-build-3");
        let orchestrator = agent("debian:orch");
        let first: Timestamp = "2026-11-24T12:00:00.5Z".parse().unwrap();
        store
            .touch_agent(
                AgentReport {
                    orchestrator: Some(&orchestrator),
                    ..report(&id, AgentKind::Claude, Some("opus"), Some("s6"))
                },
                first,
            )
            .await
            .unwrap();
        let seen = record_of(&server, &id).await;
        assert_eq!(seen["kind"], "claude");
        assert_eq!(seen["model"], "opus");
        assert_eq!(seen["launcher"], "muster-run");
        assert_eq!(seen["run"], "s6");
        assert_eq!(seen["orchestrator"], "debian:orch");
        let listed = store.agents(AgentScope::NotRetired).await.unwrap();
        assert_eq!(listed[0].orchestrator, Some(orchestrator));
        assert_eq!(instant(&seen, "first_seen"), first);
        assert_eq!(instant(&seen, "last_seen"), first);
        assert!(seen["retired_at"].is_null(), "{seen}");

        // Within the minute, and before it by the clock, nothing changes.
        let minute = Agent::LAST_SEEN_EVERY;
        for at in [
            first,
            first + minute - SignedDuration::from_nanos(1),
            first - SignedDuration::from_hours(1),
        ] {
            store
                .touch_agent(report(&id, AgentKind::Codex, None, None), at)
                .await
                .unwrap();
            assert_eq!(record_of(&server, &id).await, seen, "at {at}");
        }
        // At the minute, what it reports now is written, and `first_seen` stays.
        let next = first + minute;
        store
            .touch_agent(report(&id, AgentKind::Codex, None, None), next)
            .await
            .unwrap();
        let seen = record_of(&server, &id).await;
        assert_eq!(seen["kind"], "codex");
        assert!(
            ["model", "launcher", "run", "orchestrator"]
                .iter()
                .all(|field| seen[field].is_null()),
            "{seen}"
        );
        assert_eq!(instant(&seen, "first_seen"), first);
        assert_eq!(instant(&seen, "last_seen"), next);
        assert_eq!(
            one(&server, "SELECT VALUE id FROM agent;")
                .await
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(requests(&server).await, 0, "no key, no request record");
    });
}

#[test]
fn agents_are_listed_in_id_order_as_recorded_and_retired_ones_only_when_asked() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        assert_eq!(store.agents(AgentScope::WithRetired).await.unwrap(), []);
        let cut: Timestamp = "2026-10-01T00:00:00Z".parse().unwrap();
        let old = agent("mac:old");
        let w2 = agent("mac:w-2");
        let human = agent("debian:human");
        store
            .touch_agent(
                report(&old, AgentKind::Other, None, None),
                cut - SignedDuration::from_hours(1),
            )
            .await
            .unwrap();
        store
            .touch_agent(
                report(&w2, AgentKind::Claude, Some("opus"), Some("r-2")),
                cut,
            )
            .await
            .unwrap();
        store
            .touch_agent(report(&human, AgentKind::Human, None, None), cut)
            .await
            .unwrap();
        assert_eq!(
            store.retire_agents(cut).await.unwrap(),
            std::slice::from_ref(&old)
        );

        let all = store.agents(AgentScope::WithRetired).await.unwrap();
        let ids: Vec<&AgentId> = all.iter().map(|a| &a.id).collect();
        // By machine, then name.
        assert_eq!(ids, [&human, &old, &w2]);
        assert!(all[1].retired_at.is_some());
        assert_eq!(
            all[2],
            Agent {
                id: w2.clone(),
                kind: AgentKind::Claude,
                model: Some("opus".to_owned()),
                launcher: Some("muster-run".to_owned()),
                run: Some("r-2".to_owned()),
                orchestrator: None,
                first_seen: cut,
                last_seen: cut,
                retired_at: None,
            }
        );
        let live = store.agents(AgentScope::NotRetired).await.unwrap();
        assert_eq!(live, [all[0].clone(), all[2].clone()]);
    });
}

#[test]
fn agents_unseen_since_an_instant_are_retired_once_and_return_when_seen() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        assert_eq!(store.retire_agents(Timestamp::now()).await.unwrap(), []);
        let cut: Timestamp = "2026-10-01T00:00:00Z".parse().unwrap();
        let nano = SignedDuration::from_nanos(1);
        let ids = [
            "mac2:old",
            "mac:old",
            "debian:old",
            "mac:at-the-cut",
            "mac:new",
        ]
        .map(agent);
        for (id, seen) in ids.iter().zip([
            cut - SignedDuration::from_hours(1),
            cut - nano,
            cut - nano,
            cut,
            cut + nano,
        ]) {
            store
                .touch_agent(report(id, AgentKind::Human, None, None), seen)
                .await
                .unwrap();
        }
        let before = Timestamp::now();
        let retired = store.retire_agents(cut).await.unwrap();
        let after = Timestamp::now();
        // Those unseen since before the cut, in id order: by machine, then name.
        assert_eq!(
            retired,
            ["debian:old", "mac:old", "mac2:old"].map(agent).to_vec()
        );
        let row = record_of(&server, &ids[1]).await;
        let at = instant(&row, "retired_at");
        assert!(at >= before && at <= after, "{at}: {before}..{after}");
        assert!(
            record_of(&server, &ids[3]).await["retired_at"].is_null(),
            "seen at the cut"
        );
        // Their rows stay, and a second pass retires nobody again.
        assert_eq!(store.retire_agents(cut).await.unwrap(), []);
        assert_eq!(
            instant(&record_of(&server, &ids[1]).await, "retired_at"),
            at
        );

        // A retired agent that comes back is no longer retired.
        let back = Timestamp::now();
        store
            .touch_agent(report(&ids[1], AgentKind::Human, None, None), back)
            .await
            .unwrap();
        let row = record_of(&server, &ids[1]).await;
        assert!(row["retired_at"].is_null(), "{row}");
        assert_eq!(instant(&row, "last_seen"), back);
        // And can be retired again.
        assert_eq!(
            store
                .retire_agents(back + SignedDuration::from_secs(1))
                .await
                .unwrap()
                .len(),
            3,
            "mac:old again, and the two not yet retired"
        );
    });
}

#[test]
fn many_first_requests_of_one_agent_at_once_record_it_once() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let mut busy = 0;
        for round in 0..10 {
            let id = agent(&format!("mac:w-{round}"));
            let now = ctx_at(Timestamp::now()).now;
            let gate = Arc::new(Barrier::new(3));
            let mut racing = tokio::task::JoinSet::new();
            for _ in 0..3 {
                let (store, id, gate) = (store.clone(), id.clone(), Arc::clone(&gate));
                racing.spawn(async move {
                    gate.wait().await;
                    let touch =
                        || store.touch_agent(report(&id, AgentKind::Claude, None, None), now);
                    answered(touch).await.1
                });
            }
            for was_busy in racing.join_all().await {
                busy += u32::from(was_busy);
            }
            assert_eq!(instant(&record_of(&server, &id).await, "first_seen"), now);
        }
        assert_eq!(
            one(&server, "SELECT VALUE id FROM agent;")
                .await
                .as_array()
                .unwrap()
                .len(),
            10
        );
        eprintln!("three first requests of one agent, 10 times: {busy} answered busy");
    });
}
