//! S4's claims answer as `MemStore`'s do (docs/roadmap.md, T0 and K2; the trait's
//! documentation is the contract both follow): random sequences of claims (by id and of the
//! next ready task), renewals, releases (with and without a note), reaper passes and
//! expire-alls, with the clock moving, from a fixed seed, run against both stores. After every
//! step the answers agree, and so does every task's status, claim, `last_claim`,
//! `claim_epoch` and `rev`; at the end of each sequence, every task's history agrees too.
//!
//! The stores draw their own tokens, so a token is compared by which claim issued it: the
//! `n`th token a store handed out is token `n` on both sides. Leases are whole seconds and
//! the clock moves in whole seconds, so a step often lands exactly on a lease's end.
//!
//! Against a real `surreal start` (4.0.1), as `musterd`; each sequence has a project of its
//! own, and an expire-all after it clears its claims, so no sequence sees another's.

#[path = "support/runtime.rs"]
mod runtime;

use core::sync::atomic::{AtomicU32, Ordering};
use std::collections::{BTreeMap, BTreeSet};

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    ClaimToken, IdempotencyKey, Lease, Link, LinkKind, NoteKind, Priority, ProjectKey, ProjectName,
    Task, TaskId, TaskKind, Title,
};
use muster_store::migrate;
use muster_store::{
    ClaimGranted, ClaimRequest, ClaimTarget, ConnectOptions, Connection, Credentials, NewNote,
    NewTask, Password, ReadyQuery, RequestHash, Store, StoreError, StoredResponse, SurrealStore,
    WriteContext, Written,
};
use muster_testkit::mem::{MemClock, MemStore};
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{Config, RngSeed, TestRunner};
use runtime::run;

const AGENTS: [&str; 3] = ["mac:w-a", "mac:w-b", "debian:w-c"];
/// The tasks of each sequence: `1` and `2` plain, `3` an epic and `2`'s parent, `4` blocked
/// by `1`, which never closes.
const TASKS: u32 = 4;
const CASES: u32 = 20;

fn as_user(address: &str, login: &Login) -> ConnectOptions {
    muster_testkit::surreal::patient(ConnectOptions::new(
        format!("ws://{address}"),
        NAMESPACE,
        DATABASE,
        Credentials::Database {
            username: login.username.clone(),
            password: Password::new(login.password.clone()),
        },
    ))
}

fn t0() -> Timestamp {
    "2026-11-24T12:00:00Z".parse().unwrap()
}

fn ctx(who: &str, now: Timestamp) -> WriteContext {
    static KEYS: AtomicU32 = AtomicU32::new(0);
    let n = KEYS.fetch_add(1, Ordering::Relaxed);
    WriteContext {
        agent: who.parse().unwrap(),
        idempotency: IdempotencyKey::new(format!("k-{n}")).unwrap(),
        request_hash: RequestHash([9; 32]),
        now,
    }
}

fn response<T>(_: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "application/json".to_owned(),
        body: Vec::new(),
    }
}

fn fresh<T: core::fmt::Debug>(w: Written<T>) -> T {
    match w {
        Written::Fresh(v) => v,
        Written::Replayed(r) => panic!("replayed: {r:?}"),
    }
}

// ---------------------------------------------------------------------------------------------
// The steps
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Step {
    /// `who` claims task `task`, or the next ready one, for `lease` seconds.
    Claim {
        who: usize,
        task: Option<u32>,
        lease: i64,
    },
    /// `who` renews `task` with the token `with` last got for it.
    Renew {
        who: usize,
        with: usize,
        task: u32,
        lease: i64,
    },
    /// `who` releases `task` with the token `with` last got for it, with a note or not.
    Release {
        who: usize,
        with: usize,
        task: u32,
        note: bool,
    },
    Reap,
    ExpireAll,
    /// The clock moves on.
    Wait(i64),
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let who = 0..AGENTS.len();
    let task = 1..=TASKS;
    let lease = 1_i64..=4;
    let step = prop_oneof![
        4 => (who.clone(), proptest::option::weighted(0.8, task.clone()), lease.clone())
            .prop_map(|(who, task, lease)| Step::Claim { who, task, lease }),
        3 => (who.clone(), who.clone(), task.clone(), lease)
            .prop_map(|(who, with, task, lease)| Step::Renew { who, with, task, lease }),
        2 => (who.clone(), who, task, any::<bool>())
            .prop_map(|(who, with, task, note)| Step::Release { who, with, task, note }),
        1 => Just(Step::Reap),
        1 => Just(Step::ExpireAll),
        3 => (0_i64..=3).prop_map(Step::Wait),
    ];
    proptest::collection::vec(step, 1..40)
}

// ---------------------------------------------------------------------------------------------
// One store's side of a sequence
// ---------------------------------------------------------------------------------------------

/// A store, the tokens it has handed out in order, and the token each agent last got for each
/// task.
struct Side<S> {
    store: S,
    issued: Vec<ClaimToken>,
    held: BTreeMap<(usize, u32), ClaimToken>,
}

impl<S: Store> Side<S> {
    fn new(store: S) -> Self {
        Self {
            store,
            issued: Vec::new(),
            held: BTreeMap::new(),
        }
    }

    /// Which claim issued `token`: its place among the tokens handed out, or `?`.
    fn name(&self, token: &ClaimToken) -> String {
        self.issued
            .iter()
            .position(|t| t == token)
            .map_or_else(|| "?".to_owned(), |n| format!("token#{n}"))
    }

    /// The token `with` presents for `task`: the last it got, or one that never held it.
    fn token(&self, with: usize, task: u32) -> ClaimToken {
        self.held
            .get(&(with, task))
            .cloned()
            .unwrap_or_else(|| ClaimToken::from_hex("0f".repeat(32)).unwrap())
    }

    fn granted(&mut self, who: usize, g: &ClaimGranted) -> String {
        if !self.issued.contains(&g.token) {
            self.issued.push(g.token.clone());
        }
        self.held
            .insert((who, g.task.number.get()), g.token.clone());
        format!(
            "{} {} epoch {} until {} for {} {:?} {:?}",
            g.task,
            self.name(&g.token),
            g.epoch.get(),
            g.lease_until,
            g.lease,
            g.mode,
            g.repeat
        )
    }

    /// A task's claim fields, with its tokens named.
    fn task(&self, t: &Task) -> String {
        let claim = t.claim().map(|c| {
            format!(
                "{} {} epoch {} at {} until {} for {:?}",
                c.agent,
                self.name(&c.token),
                c.epoch.get(),
                c.claimed_at,
                c.lease_until,
                c.lease
            )
        });
        let last = t.last_claim().map(|l| {
            format!(
                "{} {} epoch {} {:?}",
                l.agent,
                self.name(&l.token),
                l.epoch.get(),
                l.ended
            )
        });
        format!(
            "{} {} claim {claim:?} last {last:?} epoch {} rev {}",
            t.id,
            t.status(),
            t.claim_epoch().get(),
            t.rev.get()
        )
    }

    async fn step(
        &mut self,
        step: &Step,
        project: &ProjectKey,
        now: Timestamp,
    ) -> Result<String, String> {
        let id = |n: u32| TaskId {
            project: project.clone(),
            number: muster_core::TaskNumber::new(core::num::NonZeroU32::new(n).unwrap()),
        };
        let err = |e: StoreError| e.to_string();
        match step {
            Step::Claim { who, task, lease } => {
                let target = match task {
                    Some(n) => ClaimTarget::Task(id(*n)),
                    None => ClaimTarget::NextReady(ReadyQuery {
                        project: Some(project.clone()),
                        labels: BTreeSet::new(),
                        limit: core::num::NonZeroU32::MIN,
                    }),
                };
                let request = ClaimRequest {
                    target,
                    lease: Lease::new(SignedDuration::from_secs(*lease)).unwrap(),
                };
                let g = self
                    .store
                    .claim(&ctx(AGENTS[*who], now), request, &response)
                    .await
                    .map_err(err)?;
                Ok(self.granted(*who, &fresh(g)))
            }
            Step::Renew {
                who,
                with,
                task,
                lease,
            } => {
                let token = self.token(*with, *task);
                let lease = Lease::new(SignedDuration::from_secs(*lease)).unwrap();
                let r = self
                    .store
                    .renew(
                        &ctx(AGENTS[*who], now),
                        &id(*task),
                        &token,
                        lease,
                        &response,
                    )
                    .await
                    .map_err(err)?;
                Ok(format!("{:?}", fresh(r)))
            }
            Step::Release {
                who,
                with,
                task,
                note,
            } => {
                let token = self.token(*with, *task);
                let note = note.then(|| NewNote {
                    kind: NoteKind::Progress,
                    body: "handing it back".to_owned(),
                });
                let t = self
                    .store
                    .release(&ctx(AGENTS[*who], now), &id(*task), &token, note, &response)
                    .await
                    .map_err(err)?;
                Ok(self.task(&fresh(t)))
            }
            Step::Reap => {
                let ended = self.store.expire_leases(now).await.map_err(err)?;
                Ok(format!(
                    "{:?}",
                    ended
                        .iter()
                        .filter(|e| e.task.project == *project)
                        .map(|e| (e.task.to_string(), e.holder.to_string()))
                        .collect::<Vec<_>>()
                ))
            }
            Step::ExpireAll => {
                let ended = self.store.expire_all(now).await.map_err(err)?;
                Ok(format!(
                    "{:?}",
                    ended
                        .iter()
                        .filter(|e| e.task.project == *project)
                        .map(|e| (e.task.to_string(), e.holder.to_string()))
                        .collect::<Vec<_>>()
                ))
            }
            Step::Wait(_) => Ok(String::new()),
        }
    }

    /// Every task of the sequence, as [`Side::task`] writes it.
    async fn tasks(&self, project: &ProjectKey) -> Vec<String> {
        let mut out = Vec::new();
        for n in 1..=TASKS {
            let id = TaskId {
                project: project.clone(),
                number: muster_core::TaskNumber::new(core::num::NonZeroU32::new(n).unwrap()),
            };
            out.push(self.task(&self.store.task(&id).await.unwrap()));
        }
        out
    }

    /// Every task's history, apart from the events' own ids.
    async fn histories(&self, project: &ProjectKey) -> Vec<String> {
        let mut out = Vec::new();
        for n in 1..=TASKS {
            let id = TaskId {
                project: project.clone(),
                number: muster_core::TaskNumber::new(core::num::NonZeroU32::new(n).unwrap()),
            };
            for e in self.store.events(&id).await.unwrap() {
                out.push(format!(
                    "{id} {:?} {:?} {:?} {:?} {:?} {}",
                    e.task.map(|t| t.position),
                    e.actor,
                    e.verb,
                    e.before,
                    e.after,
                    e.at
                ));
            }
        }
        out
    }
}

/// Sets up a sequence's project and tasks in `store`, all at `t0`.
async fn seed<S: Store>(store: &S, project: &ProjectKey) {
    let orch = "mac:orch";
    let task = |title: &str, kind: TaskKind, priority: u8| NewTask {
        project: project.clone(),
        title: Title::new(title).unwrap(),
        body: String::new(),
        kind,
        priority: Priority::try_from(priority).unwrap(),
        labels: BTreeSet::new(),
        acceptance: Vec::new(),
        files: Vec::new(),
        blocks: Vec::new(),
        parent: None,
    };
    let tid = |n: u32| TaskId {
        project: project.clone(),
        number: muster_core::TaskNumber::new(core::num::NonZeroU32::new(n).unwrap()),
    };
    for (title, kind, priority) in [
        ("one", TaskKind::Task, 2),
        ("two", TaskKind::Task, 1),
        ("epic", TaskKind::Epic, 0),
        ("waits", TaskKind::Task, 0),
    ] {
        let _ = fresh(
            store
                .create_task(&ctx(orch, t0()), task(title, kind, priority), &response)
                .await
                .unwrap(),
        );
    }
    for (kind, from, to) in [(LinkKind::ParentOf, 3, 2), (LinkKind::Blocks, 1, 4)] {
        let l = Link::new(kind, tid(from), tid(to)).unwrap();
        let _ = fresh(store.link(&ctx(orch, t0()), l, &response).await.unwrap());
    }
}

#[test]
fn random_claim_sequences_answer_as_memstore_does() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server.address(), server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let surreal = SurrealStore::open(as_user(&server.address(), server.musterd().unwrap()))
            .await
            .unwrap();

        let mut runner = TestRunner::new(Config {
            rng_seed: RngSeed::Fixed(0x5_4004),
            ..Config::default()
        });
        let strategy = steps();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for case in 0..CASES {
            let sequence = strategy.new_tree(&mut runner).unwrap().current();
            let key: ProjectKey = format!("p{case}").parse().unwrap();
            let _ = fresh(
                surreal
                    .create_project(
                        &ctx("mac:orch", t0()),
                        key.clone(),
                        ProjectName::new(key.as_str()).unwrap(),
                        &response,
                    )
                    .await
                    .unwrap(),
            );
            let mem = MemStore::with_seed(MemClock::new(t0()), u64::from(case));
            let _ = fresh(
                mem.create_project(
                    &ctx("mac:orch", t0()),
                    key.clone(),
                    ProjectName::new(key.as_str()).unwrap(),
                    &response,
                )
                .await
                .unwrap(),
            );
            seed(&mem, &key).await;
            seed(&surreal, &key).await;
            let mut m = Side::new(mem);
            let mut s = Side::new(surreal.clone());

            let mut now = t0();
            for (n, step) in sequence.iter().enumerate() {
                if let Step::Wait(by) = step {
                    now += SignedDuration::from_secs(*by);
                }
                let want = m.step(step, &key, now).await;
                let got = s.step(step, &key, now).await;
                assert_eq!(got, want, "case {case} step {n} {step:?}\n{sequence:#?}");
                assert_eq!(
                    s.tasks(&key).await,
                    m.tasks(&key).await,
                    "case {case} after step {n} {step:?}\n{sequence:#?}"
                );
                // What the sequences reached: each kind of answer.
                let kind = match &want {
                    Ok(a) => a.split_whitespace().last().unwrap_or("").to_owned(),
                    Err(e) => e.split(':').next().unwrap_or("").to_owned(),
                };
                seen.insert(format!("{}:{kind}", step_name(step)));
            }
            assert_eq!(
                s.histories(&key).await,
                m.histories(&key).await,
                "case {case}: the histories\n{sequence:#?}"
            );
            // Clear the sequence's claims, so the next one's reaper and expire-all see none.
            let _ = surreal.expire_all(now).await.unwrap();
        }
        // The sequences reached the answers that matter: takeovers, repeats, revives,
        // released and reaped claims, refusals of each kind.
        for want in [
            "claim:New",
            "claim:AlreadyYours",
            "claim:already claimed by mac",
            "claim:task isn't ready to claim",
            "renew:lease lost",
            "release:lease lost",
        ] {
            assert!(
                seen.iter().any(|s| s.starts_with(want)),
                "no {want} among {seen:#?}"
            );
        }
    });
}

fn step_name(step: &Step) -> &'static str {
    match step {
        Step::Claim { .. } => "claim",
        Step::Renew { .. } => "renew",
        Step::Release { .. } => "release",
        Step::Reap => "reap",
        Step::ExpireAll => "expire_all",
        Step::Wait(_) => "wait",
    }
}
