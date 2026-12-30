//! S6's projects, repository mappings, subscriptions and agents answer as the testkit's
//! `MemStore` does (T0, which D2's and C2's tests were written against): the same random
//! sequences of calls, from a fixed seed, run on both, give the same answers and the same
//! refusals. A project's `created_at` and an agent's `retired_at` are each store's clock, so
//! they are not compared.

#[path = "support/runtime.rs"]
mod runtime;
#[path = "support/s6.rs"]
#[expect(
    dead_code,
    reason = "this test passes each call its own request, and one server per case"
)]
mod s6;

use std::collections::BTreeSet;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    AgentId, AgentKind, NoticeKind, Priority, Project, ProjectKey, ProjectName, RepoMatch,
    Subscription, TaskKind, Title,
};
use muster_store::{
    AgentReport, AgentScope, NewTask, Store, StoreError, StoreResult, SurrealStore, WriteContext,
    Written,
};
use muster_testkit::mem::{MemClock, MemStore};
use muster_testkit::surreal::{ScratchServer, Storage};
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{Config, RngSeed, TestRunner};
use runtime::run;
use s6::{ctx_at, response, setup_on};

const KEYS: [&str; 4] = ["uwb", "uwb1", "web", "a-b"];
const ADDRESSES: [&str; 3] = ["mac:orch", "debian:orch", "mac2:x"];
const AGENTS: [&str; 3] = ["mac:w-1", "mac:w-2", "debian:w-1"];

/// Spellings of a few repositories, some the same by the rule and some only nearly.
fn repo(n: usize) -> RepoMatch {
    let remote = |url: &str| RepoMatch::Remote {
        url: url.parse().unwrap(),
    };
    let path = |machine: &str, path: &str| RepoMatch::Path {
        machine: machine.parse().unwrap(),
        path: path.to_owned(),
    };
    match n {
        0 => remote("git@github.com:org/repo.git"),
        1 => remote("https://GitHub.com/Org/Repo"),
        2 => remote("git@example.com:org/repo"),
        3 => remote("ssh://git@Example.com:22/org/repo.git"),
        4 => remote("https://example.com/Org/Repo"),
        5 => path("mac", "/src/repo"),
        6 => path("debian", "/src/repo"),
        _ => path("mac", "/src/Repo"),
    }
}

const REPOS: usize = 8;

/// One call on both stores.
#[derive(Debug, Clone)]
enum Step {
    CreateProject {
        key: usize,
        name: u8,
    },
    MapRepo {
        key: usize,
        repo: usize,
    },
    CreateTask {
        key: usize,
    },
    Projects,
    Project {
        key: usize,
    },
    ProjectForRepo {
        repo: usize,
    },
    Subscribe {
        address: usize,
        project: Option<usize>,
        notices: u8,
        expires: Option<i64>,
    },
    /// In a request at `now`, so that a subscription that has lapsed by then is met too.
    ExtendSubscription {
        address: usize,
        project: Option<usize>,
        notices: u8,
        now: i64,
    },
    Unsubscribe {
        address: usize,
        project: Option<usize>,
    },
    Subscriptions {
        at: i64,
    },
    Touch {
        agent: usize,
        minutes: i64,
        model: u8,
    },
    Retire {
        minutes: i64,
    },
    Agents {
        scope: AgentScope,
    },
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let key = 0..KEYS.len();
    let project = proptest::option::of(0..KEYS.len());
    let step = prop_oneof![
        3 => (key.clone(), 0u8..3).prop_map(|(key, name)| Step::CreateProject { key, name }),
        5 => (key.clone(), 0..REPOS).prop_map(|(key, repo)| Step::MapRepo { key, repo }),
        1 => key.clone().prop_map(|key| Step::CreateTask { key }),
        1 => Just(Step::Projects),
        1 => key.prop_map(|key| Step::Project { key }),
        3 => (0..REPOS).prop_map(|repo| Step::ProjectForRepo { repo }),
        3 => (0..ADDRESSES.len(), project.clone(), 0u8..16, proptest::option::of(-3i64..4))
            .prop_map(|(address, project, notices, expires)| Step::Subscribe {
                address, project, notices, expires,
            }),
        3 => (0..ADDRESSES.len(), project.clone(), 0u8..16, -3i64..4)
            .prop_map(|(address, project, notices, now)| Step::ExtendSubscription {
                address, project, notices, now,
            }),
        2 => (0..ADDRESSES.len(), project)
            .prop_map(|(address, project)| Step::Unsubscribe { address, project }),
        2 => (-4i64..5).prop_map(|at| Step::Subscriptions { at }),
        3 => (0..AGENTS.len(), 0i64..8, 0u8..3)
            .prop_map(|(agent, minutes, model)| Step::Touch { agent, minutes, model }),
        1 => (0i64..8).prop_map(|minutes| Step::Retire { minutes }),
        2 => prop_oneof![Just(AgentScope::NotRetired), Just(AgentScope::WithRetired)]
            .prop_map(|scope| Step::Agents { scope }),
    ];
    proptest::collection::vec(step, 20..60)
}

/// Half-minute steps from a fixed instant, so touches fall inside and outside the minute.
fn at(halves: i64) -> Timestamp {
    let start: Timestamp = "2026-11-24T12:00:00Z".parse().unwrap();
    start + SignedDuration::from_secs(30 * halves)
}

/// The default kinds whose bits `notices` has.
fn kinds(notices: u8) -> BTreeSet<NoticeKind> {
    NoticeKind::DEFAULT
        .into_iter()
        .enumerate()
        .filter(|(bit, _)| notices & (1 << bit) != 0)
        .map(|(_, kind)| kind)
        .collect()
}

/// A write's answer or its refusal, as text, so the two stores' can be compared.
fn answer<T: core::fmt::Debug>(result: StoreResult<Written<T>>) -> String {
    match result {
        Ok(Written::Fresh(value)) => format!("{value:?}"),
        Ok(Written::Replayed(r)) => format!("replayed {r:?}"),
        Err(e) => refusal(&e),
    }
}

fn refusal(e: &StoreError) -> String {
    format!("refused ({:?}): {e}", e.exit_code())
}

/// A project without the creation time, which is each store's own clock's.
fn timeless(mut project: Project) -> Project {
    project.created_at = Timestamp::UNIX_EPOCH;
    project
}

fn projects_answer<T: core::fmt::Debug>(result: StoreResult<T>, clean: impl Fn(T) -> T) -> String {
    match result {
        Ok(value) => format!("{:?}", clean(value)),
        Err(e) => refusal(&e),
    }
}

/// Runs `step` on `store` and answers as text.
async fn apply<S: Store>(store: &S, c: &WriteContext, step: &Step) -> String {
    let key = |n: usize| -> ProjectKey { KEYS[n].parse().unwrap() };
    let agent = |s: &str| -> AgentId { s.parse().unwrap() };
    match step {
        Step::CreateProject { key: k, name } => {
            let name = ProjectName::new(format!("name {name}")).unwrap();
            match store.create_project(c, key(*k), name, &response).await {
                Ok(Written::Fresh(p)) => format!("{:?}", timeless(p)),
                other => answer(other),
            }
        }
        Step::MapRepo { key: k, repo: r } => {
            match store.map_repo(c, &key(*k), repo(*r), &response).await {
                Ok(Written::Fresh(p)) => format!("{:?}", timeless(p)),
                other => answer(other),
            }
        }
        Step::CreateTask { key: k } => {
            let task = NewTask {
                project: key(*k),
                title: Title::new("a task").unwrap(),
                body: String::new(),
                kind: TaskKind::Task,
                priority: Priority::DEFAULT,
                labels: BTreeSet::new(),
                acceptance: Vec::new(),
                files: Vec::new(),
                blocks: Vec::new(),
                parent: None,
            };
            match store.create_task(c, task, &response).await {
                Ok(Written::Fresh(t)) => t.id.to_string(),
                other => answer(other),
            }
        }
        Step::Projects => projects_answer(store.projects().await, |all| {
            all.into_iter().map(timeless).collect()
        }),
        Step::Project { key: k } => projects_answer(store.project(&key(*k)).await, timeless),
        Step::ProjectForRepo { repo: r } => {
            projects_answer(store.project_for_repo(&repo(*r)).await, timeless)
        }
        Step::Subscribe {
            address,
            project,
            notices,
            expires,
        } => {
            let subscription = Subscription {
                agent: agent(ADDRESSES[*address]),
                project: project.map(key),
                notices: kinds(*notices),
                expires_at: expires.map(at),
            };
            answer(store.subscribe(c, subscription, &response).await)
        }
        Step::ExtendSubscription {
            address,
            project,
            notices,
            now,
        } => {
            let project = project.map(key);
            let c = WriteContext {
                agent: agent(ADDRESSES[*address]),
                now: at(*now),
                ..c.clone()
            };
            answer(
                store
                    .extend_subscription(&c, project.as_ref(), kinds(*notices), &response)
                    .await,
            )
        }
        Step::Unsubscribe { address, project } => {
            let project = project.map(key);
            let subscriber = agent(ADDRESSES[*address]);
            answer(
                store
                    .unsubscribe(c, &subscriber, project.as_ref(), &response)
                    .await,
            )
        }
        Step::Subscriptions { at: now } => {
            projects_answer(store.subscriptions(at(*now)).await, |s| s)
        }
        Step::Touch {
            agent: n,
            minutes,
            model,
        } => touch(store, AGENTS[*n], *minutes, *model).await,
        Step::Retire { minutes } => {
            projects_answer(store.retire_agents(at(*minutes)).await, |ids| ids)
        }
        Step::Agents { scope } => agents_answer(store, *scope).await,
    }
}

/// What `touch_agent` answers for `id` at `minutes`, reporting `model-<model>` and a
/// launcher, run and orchestrator when `model` isn't 0.
async fn touch<S: Store>(store: &S, id: &str, minutes: i64, model: u8) -> String {
    let id: AgentId = id.parse().unwrap();
    let model = (model > 0).then(|| format!("model-{model}"));
    let orchestrator: Option<AgentId> = model
        .as_ref()
        .map(|m| format!("debian:{m}").parse().unwrap());
    let report = AgentReport {
        agent: &id,
        kind: AgentKind::Claude,
        model: model.as_deref(),
        launcher: model.as_ref().map(|_| "rex-agent"),
        run: model.as_deref(),
        orchestrator: orchestrator.as_ref(),
    };
    format!(
        "{:?}",
        store
            .touch_agent(report, at(minutes))
            .await
            .map_err(|e| refusal(&e))
    )
}

/// What `agents` answers, with `retired_at`, each store's clock, as whether it is set.
async fn agents_answer<S: Store>(store: &S, scope: AgentScope) -> String {
    match store.agents(scope).await {
        Ok(agents) => format!(
            "{:?}",
            agents
                .into_iter()
                .map(|mut a| {
                    a.retired_at = a.retired_at.map(|_| Timestamp::UNIX_EPOCH);
                    a
                })
                .collect::<Vec<_>>()
        ),
        Err(e) => refusal(&e),
    }
}

/// Every agent as the store holds it, with `retired_at` as whether it is set.
async fn surreal_agents(server: &ScratchServer) -> Vec<String> {
    let rows = server
        .sql(
            "SELECT VALUE [record::id(id)[0], record::id(id)[1], kind, model, launcher, run, \
             first_seen, last_seen, retired_at != NONE, orchestrator] FROM agent;",
        )
        .await
        .unwrap()
        .swap_remove(0);
    let mut found: Vec<String> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            let id = format!("{}:{}", r[0].as_str().unwrap(), r[1].as_str().unwrap());
            let time = |v: &serde_json::Value| v.as_str().unwrap().parse::<Timestamp>().unwrap();
            format!(
                "{id} {} {:?} {:?} {:?} {} {} {} {:?}",
                r[2].as_str().unwrap(),
                r[3].as_str(),
                r[4].as_str(),
                r[5].as_str(),
                time(&r[6]),
                time(&r[7]),
                r[8].as_bool().unwrap(),
                r[9].as_str()
            )
        })
        .collect();
    found.sort();
    found
}

fn mem_agents(mem: &MemStore) -> Vec<String> {
    let mut found: Vec<String> = AGENTS
        .iter()
        .filter_map(|id| mem.agent(&id.parse().unwrap()))
        .map(|a| {
            format!(
                "{} {} {:?} {:?} {:?} {} {} {} {:?}",
                a.id,
                serde_json::to_value(a.kind).unwrap().as_str().unwrap(),
                a.model.as_deref(),
                a.launcher.as_deref(),
                a.run.as_deref(),
                a.first_seen,
                a.last_seen,
                a.retired_at.is_some(),
                a.orchestrator.as_ref().map(ToString::to_string).as_deref()
            )
        })
        .collect();
    found.sort();
    found
}

#[test]
fn random_calls_are_answered_as_the_in_memory_store_answers_them() {
    run(|| async {
        let mut runner = TestRunner::new(Config {
            rng_seed: RngSeed::Fixed(0x5_6001),
            ..Config::default()
        });
        let strategy = steps();
        let mut seen = BTreeSet::new();
        for case in 0..12 {
            let sequence = strategy.new_tree(&mut runner).unwrap().current();
            // A fresh database each time.
            let Some((server, surreal)) = setup_on(Storage::Memory).await else {
                return;
            };
            let surreal: SurrealStore = surreal;
            let mem = MemStore::new(MemClock::new(Timestamp::now()));
            for (n, step) in sequence.iter().enumerate() {
                let c = ctx_at(at(0));
                let want = apply(&mem, &c, step).await;
                let got = apply(&surreal, &c, step).await;
                assert_eq!(got, want, "case {case}, step {n}: {step:?}\n{sequence:#?}");
                for word in ["already mapped", "exists", "not found"] {
                    if got.contains(word) {
                        seen.insert(word);
                    }
                }
                assert_eq!(
                    surreal_agents(&server).await,
                    mem_agents(&mem),
                    "case {case}, step {n}: {step:?}"
                );
            }
        }
        // The sequences reached the refusals, so they were compared too.
        for word in ["already mapped", "exists", "not found"] {
            assert!(seen.contains(word), "never {word}: {seen:?}");
        }
    });
}
