//! S5's lifecycle and notes answer as `MemStore`'s do (docs/roadmap.md, T0 and K2; the trait's
//! documentation is the contract both follow): random sequences of closes (each outcome, with
//! and without a report, with a token, none or `--force`), blocks, unblocks, reopens, deferrals
//! set and cleared, notes, and S4's claims, renewals, releases and reaper passes among them, with
//! the clock moving, from a fixed seed, run against both stores. After every step the answers
//! agree, and so does every task's state, claim, `last_claim`, deferral and `rev` (so each
//! dependant's and child's bump); at the end of each sequence every task's notes and history
//! agree too.
//!
//! The stores draw their own tokens, so a token is compared by which claim issued it: the `n`th
//! token a store handed out is token `n` on both sides.
//!
//! Against a real `surreal start` (4.0.1), as `musterd`; each sequence has a project of its own,
//! and an expire-all after it clears its claims, so no sequence sees another's.

#[path = "support/runtime.rs"]
mod runtime;

use core::sync::atomic::{AtomicU32, Ordering};
use std::collections::{BTreeMap, BTreeSet};

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    BlockedOn, ClaimToken, Credential, IdempotencyKey, Lease, Link, LinkKind, NoteKind, Outcome,
    Priority, ProjectKey, ProjectName, Task, TaskId, TaskKind, Title,
};
use muster_store::migrate;
use muster_store::{
    BlockRequest, ClaimGranted, ClaimRequest, ClaimTarget, CloseRequest, ConnectOptions,
    Connection, Credentials, NewTask, Password, RequestHash, Store, StoreError, StoredResponse,
    SurrealStore, WriteContext, Written,
};
use muster_testkit::mem::{MemClock, MemStore};
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{Config, RngSeed, TestRunner};
use runtime::run;

const AGENTS: [&str; 3] = ["mac:w-a", "mac:w-b", "mac:orch"];
/// The tasks of each sequence: `1` blocks `4`; `3` is `2`'s parent and an epic; `5` has a
/// `duplicates` edge to `2`, so it can close as a duplicate; `1` and `4` can't.
const TASKS: u32 = 5;
const CASES: u32 = 24;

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

/// What a close or a block presents.
#[derive(Debug, Clone, Copy)]
enum Cred {
    None,
    /// The token the acting agent last got for the task.
    Own,
    /// The token this agent last got for the task.
    Token(usize),
    Force,
}

#[derive(Debug, Clone)]
enum Step {
    Claim {
        who: usize,
        task: u32,
        lease: i64,
    },
    Renew {
        who: usize,
        task: u32,
        lease: i64,
    },
    Release {
        who: usize,
        task: u32,
    },
    Close {
        who: usize,
        task: u32,
        cred: Cred,
        outcome: Outcome,
        report: bool,
    },
    /// Closes `task` with `duplicate_of`.
    CloseDuplicate {
        who: usize,
        task: u32,
        cred: Cred,
        of: u32,
        report: bool,
    },
    Block {
        who: usize,
        task: u32,
        cred: Cred,
    },
    Unblock {
        task: u32,
    },
    Reopen {
        task: u32,
    },
    /// Defers `task` for this many seconds, or clears its deferral.
    Defer {
        task: u32,
        by: Option<i64>,
    },
    /// A note, of one of two sources or of none.
    Note {
        who: usize,
        task: u32,
        source: Option<u8>,
    },
    Reap,
    /// The clock moves on; it may step back, to show notes keep commit order.
    Wait(i64),
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let who = || 0..AGENTS.len();
    let task = || 1..=TASKS;
    let cred = prop_oneof![
        1 => Just(Cred::None),
        2 => Just(Cred::Own),
        1 => (0..AGENTS.len()).prop_map(Cred::Token),
        1 => Just(Cred::Force),
    ];
    let outcome = prop_oneof![
        Just(Outcome::Done),
        Just(Outcome::Wontfix),
        Just(Outcome::Duplicate),
        Just(Outcome::Superseded),
    ];
    let step = prop_oneof![
        4 => (who(), task(), 1_i64..=4).prop_map(|(who, task, lease)| Step::Claim { who, task, lease }),
        2 => (who(), task(), 1_i64..=4).prop_map(|(who, task, lease)| Step::Renew { who, task, lease }),
        1 => (who(), task()).prop_map(|(who, task)| Step::Release { who, task }),
        4 => (who(), task(), cred.clone(), outcome, any::<bool>())
            .prop_map(|(who, task, cred, outcome, report)| Step::Close { who, task, cred, outcome, report }),
        3 => (who(), task(), cred.clone(), task(), any::<bool>())
            .prop_map(|(who, task, cred, of, report)| Step::CloseDuplicate { who, task, cred, of, report }),
        3 => (who(), task(), cred).prop_map(|(who, task, cred)| Step::Block { who, task, cred }),
        2 => task().prop_map(|task| Step::Unblock { task }),
        3 => task().prop_map(|task| Step::Reopen { task }),
        2 => (task(), proptest::option::of(0_i64..=5)).prop_map(|(task, by)| Step::Defer { task, by }),
        3 => (who(), task(), proptest::option::of(0_u8..2))
            .prop_map(|(who, task, source)| Step::Note { who, task, source }),
        2 => Just(Step::Reap),
        3 => (-2_i64..=3).prop_map(Step::Wait),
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

    fn name(&self, token: &ClaimToken) -> String {
        self.issued
            .iter()
            .position(|t| t == token)
            .map_or_else(|| "?".to_owned(), |n| format!("token#{n}"))
    }

    fn token(&self, with: usize, task: u32) -> ClaimToken {
        self.held
            .get(&(with, task))
            .cloned()
            .unwrap_or_else(|| ClaimToken::from_hex("0f".repeat(32)).unwrap())
    }

    fn credential(&self, cred: Cred, who: usize, task: u32) -> Credential {
        match cred {
            Cred::None => Credential::NoToken,
            Cred::Own => Credential::Token(self.token(who, task)),
            Cred::Token(with) => Credential::Token(self.token(with, task)),
            Cred::Force => Credential::Force,
        }
    }

    fn granted(&mut self, who: usize, g: &ClaimGranted) -> String {
        if !self.issued.contains(&g.token) {
            self.issued.push(g.token.clone());
        }
        self.held
            .insert((who, g.task.number.get()), g.token.clone());
        format!(
            "{} {} epoch {} until {}",
            g.task,
            self.name(&g.token),
            g.epoch.get(),
            g.lease_until
        )
    }

    /// A task's lifecycle fields, with its tokens named.
    fn task(&self, t: &Task) -> String {
        let claim = t.claim().map(|c| {
            format!(
                "{} {} epoch {} at {} until {}",
                c.agent,
                self.name(&c.token),
                c.epoch.get(),
                c.claimed_at,
                c.lease_until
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
            "{} {} claim {claim:?} last {last:?} blocked {:?} closure {:?} defer {:?} epoch {} rev {}",
            t.id,
            t.status(),
            t.state().blocked(),
            t.state().closure(),
            t.defer_until,
            t.claim_epoch().get(),
            t.rev.get()
        )
    }

    async fn close(
        &self,
        who: usize,
        request: CloseRequest,
        now: Timestamp,
    ) -> Result<String, String> {
        let t = self
            .store
            .close(&ctx(AGENTS[who], now), request, &response)
            .await
            .map_err(|e| e.to_string())?;
        Ok(self.task(&fresh(t)))
    }

    async fn step(
        &mut self,
        step: &Step,
        project: &ProjectKey,
        now: Timestamp,
    ) -> Result<String, String> {
        let id = |n: u32| task_id(project, n);
        let err = |e: StoreError| e.to_string();
        match step {
            Step::Close {
                who,
                task,
                cred,
                outcome,
                report,
            } => {
                let request = CloseRequest {
                    task: id(*task),
                    credential: self.credential(*cred, *who, *task),
                    outcome: *outcome,
                    duplicate_of: None,
                    report: report.then(|| format!("report at {now}")),
                };
                self.close(*who, request, now).await
            }
            Step::CloseDuplicate {
                who,
                task,
                cred,
                of,
                report,
            } => {
                let request = CloseRequest {
                    task: id(*task),
                    credential: self.credential(*cred, *who, *task),
                    outcome: Outcome::Duplicate,
                    duplicate_of: Some(id(*of)),
                    report: report.then(|| format!("report at {now}")),
                };
                self.close(*who, request, now).await
            }
            Step::Block { who, task, cred } => {
                let request = BlockRequest {
                    task: id(*task),
                    credential: self.credential(*cred, *who, *task),
                    on: BlockedOn::External,
                    reason: "waiting".to_owned(),
                };
                let t = self
                    .store
                    .block(&ctx(AGENTS[*who], now), request, &response)
                    .await
                    .map_err(err)?;
                Ok(self.task(&fresh(t)))
            }
            Step::Unblock { task } => {
                let t = self
                    .store
                    .unblock(&ctx(AGENTS[2], now), &id(*task), &response)
                    .await
                    .map_err(err)?;
                Ok(self.task(&fresh(t)))
            }
            Step::Reopen { task } => {
                let t = self
                    .store
                    .reopen(
                        &ctx(AGENTS[2], now),
                        &id(*task),
                        "again".to_owned(),
                        &response,
                    )
                    .await
                    .map_err(err)?;
                Ok(self.task(&fresh(t)))
            }
            Step::Defer { task, by } => {
                let until = by.map(|s| now + SignedDuration::from_secs(s));
                let t = self
                    .store
                    .defer(&ctx(AGENTS[2], now), &id(*task), until, &response)
                    .await
                    .map_err(err)?;
                Ok(self.task(&fresh(t)))
            }
            Step::Note { who, task, source } => {
                let n = self
                    .store
                    .add_note(
                        &ctx(AGENTS[*who], now),
                        &id(*task),
                        NoteKind::Question,
                        format!("at {now}"),
                        source.map(|n| format!("source {n}").parse().unwrap()),
                        &response,
                    )
                    .await
                    .map_err(err)?;
                Ok(format!("{:?}", fresh(n)))
            }
            _ => self.claim_step(step, project, now).await,
        }
    }

    /// S4's steps among the lifecycle's: claims, renewals, releases, reaper passes, waits.
    async fn claim_step(
        &mut self,
        step: &Step,
        project: &ProjectKey,
        now: Timestamp,
    ) -> Result<String, String> {
        let id = |n: u32| task_id(project, n);
        let err = |e: StoreError| e.to_string();
        let lease = |n: i64| Lease::new(SignedDuration::from_secs(n)).unwrap();
        match step {
            Step::Claim {
                who,
                task,
                lease: n,
            } => {
                let request = ClaimRequest {
                    target: ClaimTarget::Task(id(*task)),
                    lease: lease(*n),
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
                task,
                lease: n,
            } => {
                let token = self.token(*who, *task);
                let r = self
                    .store
                    .renew(
                        &ctx(AGENTS[*who], now),
                        &id(*task),
                        &token,
                        lease(*n),
                        &response,
                    )
                    .await
                    .map_err(err)?;
                Ok(format!("{:?}", fresh(r)))
            }
            Step::Release { who, task } => {
                let token = self.token(*who, *task);
                let t = self
                    .store
                    .release(&ctx(AGENTS[*who], now), &id(*task), &token, None, &response)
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
            _ => Ok(String::new()),
        }
    }

    async fn tasks(&self, project: &ProjectKey) -> Vec<String> {
        let mut out = Vec::new();
        for n in 1..=TASKS {
            out.push(self.task(&self.store.task(&task_id(project, n)).await.unwrap()));
        }
        out
    }

    /// Every task's notes and history, apart from the events' own ids.
    async fn histories(&self, project: &ProjectKey) -> Vec<String> {
        let mut out = Vec::new();
        for n in 1..=TASKS {
            let id = task_id(project, n);
            for note in self.store.notes(&id).await.unwrap() {
                out.push(format!("{id} note {note:?}"));
            }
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

fn task_id(project: &ProjectKey, n: u32) -> TaskId {
    TaskId {
        project: project.clone(),
        number: muster_core::TaskNumber::new(core::num::NonZeroU32::new(n).unwrap()),
    }
}

/// Sets up a sequence's tasks and edges in `store`, all at `t0`.
async fn seed<S: Store>(store: &S, project: &ProjectKey) {
    let orch = AGENTS[2];
    let task = |title: &str, kind: TaskKind| NewTask {
        project: project.clone(),
        title: Title::new(title).unwrap(),
        body: String::new(),
        kind,
        priority: Priority::DEFAULT,
        labels: BTreeSet::new(),
        acceptance: Vec::new(),
        files: Vec::new(),
        blocks: Vec::new(),
        parent: None,
    };
    for (title, kind) in [
        ("one", TaskKind::Task),
        ("two", TaskKind::Task),
        ("epic", TaskKind::Epic),
        ("waits", TaskKind::Task),
        ("dup", TaskKind::Task),
    ] {
        let _ = fresh(
            store
                .create_task(&ctx(orch, t0()), task(title, kind), &response)
                .await
                .unwrap(),
        );
    }
    for (kind, from, to) in [
        (LinkKind::ParentOf, 3, 2),
        (LinkKind::Blocks, 1, 4),
        (LinkKind::Duplicates, 5, 2),
    ] {
        let l = Link::new(kind, task_id(project, from), task_id(project, to)).unwrap();
        let _ = fresh(store.link(&ctx(orch, t0()), l, &response).await.unwrap());
    }
}

#[test]
fn random_lifecycle_sequences_answer_as_memstore_does() {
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
            rng_seed: RngSeed::Fixed(0x5_5005),
            ..Config::default()
        });
        let strategy = steps();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let fixed = by_hand();
        let cases = u32::try_from(fixed.len()).unwrap() + CASES;
        let mut fixed = fixed.into_iter();
        for case in 0..cases {
            let sequence = fixed
                .next()
                .unwrap_or_else(|| strategy.new_tree(&mut runner).unwrap().current());
            let key: ProjectKey = format!("p{case}").parse().unwrap();
            // S6 owns `create_project`; until it lands, root makes SurrealDB's project.
            server
                .sql(&format!("CREATE project:{key} SET name = '{key}';"))
                .await
                .unwrap();
            let mem = MemStore::with_seed(MemClock::new(t0()), u64::from(case));
            let _ = fresh(
                mem.create_project(
                    &ctx(AGENTS[2], t0()),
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
                let kind = match &want {
                    Ok(a) => a.split_whitespace().nth(1).unwrap_or("").to_owned(),
                    Err(e) => e.split(':').next().unwrap_or("").to_owned(),
                };
                seen.insert(format!("{}:{kind}", step_name(step)));
            }
            let history = m.histories(&key).await;
            // A close or block that revived a reaped claim in passing.
            if history.windows(2).any(|w| {
                w[0].contains("Revived") && (w[1].contains("Closed") || w[1].contains("Blocked"))
            }) {
                seen.insert("history:revived in passing".to_owned());
            }
            assert_eq!(
                s.histories(&key).await,
                history,
                "case {case}: the notes and histories\n{sequence:#?}"
            );
            let _ = surreal.expire_all(now).await.unwrap();
        }
        assert_reached(&seen);
    });
}

fn step_name(step: &Step) -> &'static str {
    match step {
        Step::Claim { .. } => "claim",
        Step::Renew { .. } => "renew",
        Step::Release { .. } => "release",
        Step::Close { .. } => "close",
        Step::CloseDuplicate { .. } => "close-duplicate",
        Step::Block { .. } => "block",
        Step::Unblock { .. } => "unblock",
        Step::Reopen { .. } => "reopen",
        Step::Defer { .. } => "defer",
        Step::Note { .. } => "note",
        Step::Reap => "reap",
        Step::Wait(_) => "wait",
    }
}

/// Two sequences by hand, run first, for what a random one rarely reaches: a reaped holder
/// closes, or blocks, with its own token, reviving its claim in passing; then a note, a reopen
/// and an unblock of the task it left.
fn by_hand() -> [Vec<Step>; 5] {
    let duplicate = |task, of| Step::CloseDuplicate {
        who: 2,
        task,
        cred: Cred::Force,
        of,
        report: true,
    };
    let then = |end: Step| {
        vec![
            Step::Claim {
                who: 0,
                task: 1,
                lease: 1,
            },
            Step::Wait(2),
            Step::Reap,
            end,
            Step::Note {
                who: 0,
                task: 1,
                source: Some(0),
            },
            Step::Note {
                who: 1,
                task: 1,
                source: Some(0),
            },
            Step::Reopen { task: 1 },
            Step::Unblock { task: 1 },
        ]
    };
    [
        then(Step::Close {
            who: 0,
            task: 1,
            cred: Cred::Own,
            outcome: Outcome::Done,
            report: true,
        }),
        then(Step::Block {
            who: 0,
            task: 1,
            cred: Cred::Own,
        }),
        // The target is a dependant, and the close revives the claim in passing.
        then(Step::CloseDuplicate {
            who: 0,
            task: 1,
            cred: Cred::Own,
            of: 4,
            report: true,
        }),
        // A closed duplicate with two edges, a path back, and a closed duplicate reopened.
        vec![
            duplicate(5, 4),
            duplicate(1, 5),
            duplicate(2, 5),
            duplicate(4, 5),
            Step::Reopen { task: 5 },
            duplicate(4, 5),
            duplicate(1, 5),
            duplicate(5, 1),
            duplicate(5, 2),
        ],
        vec![
            Step::Claim {
                who: 0,
                task: 1,
                lease: 4,
            },
            Step::Close {
                who: 1,
                task: 1,
                cred: Cred::None,
                outcome: Outcome::Wontfix,
                report: false,
            },
        ],
    ]
}

/// Fails unless the sequences reached each kind of answer that matters.
fn assert_reached(seen: &BTreeSet<String>) {
    // The sequences reached the answers that matter: each transition, and refusals of
    // each kind.
    for want in [
        "close:closed",
        "close:closing as done needs a claim",
        "close:closing as duplicate needs a duplicates edge",
        "close:already claimed by",
        "close:lease lost",
        "block:blocked",
        "block:block isn't allowed",
        "unblock:open",
        "unblock:unblock isn't allowed",
        "reopen:open",
        "reopen:reopen isn't allowed",
        "defer:open",
        "defer:defer isn't allowed",
        "note:{",
        "history:revived in passing",
        "close-duplicate:closed",
        "close-duplicate:the target's duplicates edges lead back",
    ] {
        assert!(
            seen.iter().any(|s| s.starts_with(want)),
            "no {want} among {seen:#?}"
        );
    }
}
