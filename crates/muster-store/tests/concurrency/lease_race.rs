//! Real-store clients and negative controls for the whole-lease model.
use super::{
    Client, Credential, GaveUp, History, Lease, Link, LinkKind, Outcome, Recorder, SignedDuration,
    Store, StoreError, StoreResult, SurrealStore, Task, TaskId, Timestamp, at, by_hand, by_id,
    check, clients, create, fresh, racer, response, run, scale, setup, task_record,
};
use muster_core::{AgentId, BlockedOn, ClaimEnd, ClaimToken};
use muster_store::{BlockRequest, CloseRequest, WriteContext, Written};
use muster_testkit::history::lease::{Answer, Call, LeaseLife, Op, Owner, State};
use muster_testkit::proxy::{FaultProxy, Request, RequestGate};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

type Log = Recorder<(TaskId, Call), Answer>;

/// The lease lengths a claim or renewal asks for. A short renewal of a long lease must
/// keep the longer deadline (#351), and only two lengths make that observable.
const LEASES: [SignedDuration; 2] = [SignedDuration::from_secs(8), SignedDuration::from_secs(30)];

/// The tokens each agent has been granted, by task. Workers on one agent share them, so a
/// holder can race its launcher with the same token.
type Tokens = Arc<Mutex<BTreeMap<(AgentId, TaskId), ClaimToken>>>;

fn state(w: Written<Task>) -> Answer {
    Answer::State(Box::new(State::from(&fresh(w))))
}

async fn request(
    store: &SurrealStore,
    id: &TaskId,
    ctx: &WriteContext,
    op: &Op,
) -> StoreResult<Answer> {
    match op {
        Op::Claim(agent, lease) => {
            let mut req = by_id(id);
            req.lease = Lease::new(*lease).unwrap();
            let g = fresh(store.claim(ctx, req, &response).await?);
            assert_eq!(&g.task, id);
            Ok(Answer::Granted(
                Owner {
                    agent: agent.clone(),
                    epoch: g.epoch,
                    token: Some(g.token),
                },
                g.lease_until,
                g.mode,
                g.repeat,
            ))
        }
        Op::Renew(t, lease) => {
            let lease = Lease::new(*lease).unwrap();
            let r = fresh(store.renew(ctx, id, t, lease, &response).await?);
            Ok(Answer::Renewed(r.lease_until, r.mode))
        }
        Op::Release(t) => store.release(ctx, id, t, None, &response).await.map(state),
        Op::Close(c, o) => store
            .close(
                ctx,
                CloseRequest {
                    task: id.clone(),
                    credential: c.clone(),
                    outcome: *o,
                    duplicate_of: None,
                    report: Some("finished".into()),
                },
                &response,
            )
            .await
            .map(state),
        Op::Block(c) => store
            .block(
                ctx,
                BlockRequest {
                    task: id.clone(),
                    credential: c.clone(),
                    on: BlockedOn::External,
                    reason: "waiting".into(),
                },
                &response,
            )
            .await
            .map(state),
        Op::Unblock => store.unblock(ctx, id, &response).await.map(state),
        Op::Reopen => store
            .reopen(ctx, id, "again".into(), &response)
            .await
            .map(state),
        Op::Read => store
            .task(id)
            .await
            .map(|t| Answer::State(Box::new(State::from(&t)))),
        Op::Expire { .. } => unreachable!("the reaper records a whole pass"),
    }
}

#[derive(Clone)]
struct Race {
    log: Log,
    tasks: Arc<Vec<TaskId>>,
    clock: Arc<AtomicU32>,
    /// A recent short-lease deadline, so regular passes can land on the exact expiry boundary.
    deadline: Arc<Mutex<Option<Timestamp>>>,
    /// Calls that ran out of conflict retries.
    busy: Arc<AtomicU32>,
    /// Calls and passes past the store's deadline, whose effect is unknown.
    timed_out: Arc<AtomicU32>,
}

impl Race {
    fn new(tasks: Vec<TaskId>) -> Self {
        Self {
            log: Log::new(),
            tasks: Arc::new(tasks),
            clock: Arc::default(),
            deadline: Arc::default(),
            busy: Arc::default(),
            timed_out: Arc::default(),
        }
    }

    fn now(&self) -> Timestamp {
        Timestamp::UNIX_EPOCH
            + SignedDuration::from_secs(i64::from(self.clock.fetch_add(1, Ordering::Relaxed)))
    }

    async fn call(&self, n: u32, store: &SurrealStore, id: &TaskId, op: Op) -> Option<Answer> {
        let ctx = at(&agent_of(n).to_string(), self.now());
        let pending = self.log.invoke(
            Client(n),
            (
                id.clone(),
                Call {
                    now: ctx.now,
                    op: op.clone(),
                },
            ),
        );
        let answer = match request(store, id, &ctx, &op).await {
            Ok(a) => a,
            Err(StoreError::AlreadyClaimed { holder }) => Answer::Held(holder),
            Err(StoreError::LeaseLost(l)) => Answer::Lost(l),
            Err(StoreError::Rule(r)) => Answer::Rule(r),
            Err(StoreError::NotReady(r)) => Answer::NotReady(r),
            Err(StoreError::DuplicateWithoutEdge) => Answer::MissingEdge,
            Err(StoreError::Busy) => {
                self.busy.fetch_add(1, Ordering::Relaxed);
                Answer::Busy
            }
            Err(e) if GaveUp::from_error(&e) == Some(GaveUp::TimedOut) => {
                self.timed_out.fetch_add(1, Ordering::Relaxed);
                pending.unknown();
                return None;
            }
            Err(e) => panic!("{op:?}: {e}"),
        };
        pending.returned(answer.clone());
        match &answer {
            Answer::Granted(_, until, _, _) | Answer::Renewed(until, _)
                if *until <= ctx.now + LEASES[0] =>
            {
                *self.deadline.lock().unwrap() = Some(*until);
            }
            _ => {}
        }
        Some(answer)
    }

    /// One reaper pass at `now`, recorded as one call on every task.
    async fn pass(&self, store: &SurrealStore, all: bool, now: Timestamp) {
        let calls: Vec<_> = self
            .tasks
            .iter()
            .map(|id| {
                self.log.invoke(
                    Client(99),
                    (
                        id.clone(),
                        Call {
                            now,
                            op: Op::Expire { all },
                        },
                    ),
                )
            })
            .collect();
        let result = if all {
            store.expire_all(now).await
        } else {
            store.expire_leases(now).await
        };
        match result {
            Ok(expired) => {
                let mut ended = BTreeMap::new();
                for e in expired {
                    assert!(ended.insert(e.task, e.holder).is_none());
                }
                for (id, c) in self.tasks.iter().zip(calls) {
                    let answer = ended.remove(id).map_or(
                        if all {
                            Answer::Kept
                        } else {
                            Answer::NotReported
                        },
                        Answer::Expired,
                    );
                    c.returned(answer);
                }
                assert!(ended.is_empty());
            }
            Err(e) if GaveUp::from_error(&e).is_some() => {
                let tally = if GaveUp::from_error(&e) == Some(GaveUp::Busy) {
                    &self.busy
                } else {
                    &self.timed_out
                };
                tally.fetch_add(1, Ordering::Relaxed);
                // An interrupted pass may have committed any prefix of its candidates.
                for c in calls {
                    c.unknown();
                }
            }
            Err(e) => panic!("expiry pass: {e}"),
        }
    }
}

fn random_op(rng: &mut fastrand::Rng, agent: &AgentId, token: &ClaimToken) -> Op {
    let credential = match rng.u8(0..4) {
        0 => Credential::Force,
        1 => Credential::NoToken,
        _ => Credential::Token(token.clone()),
    };
    let lease = *rng.choice(LEASES.iter()).unwrap();
    match rng.u8(0..17) {
        0..=4 => Op::Claim(agent.clone(), lease),
        5..=7 => Op::Renew(token.clone(), lease),
        8 => Op::Release(token.clone()),
        9..=10 => Op::Block(credential),
        11..=12 => Op::Close(
            credential,
            *rng.choice(
                [
                    Outcome::Done,
                    Outcome::Duplicate,
                    Outcome::Wontfix,
                    Outcome::Superseded,
                ]
                .iter(),
            )
            .unwrap(),
        ),
        13 => Op::Unblock,
        14 => Op::Reopen,
        // A read mid-run sees `last_claim` while the task is held, which a later end of
        // the claim would overwrite before the final read.
        _ => Op::Read,
    }
}

/// The agent a client acts as: workers 0 and 1 share one, as do 2 and 3, so a holder and
/// its launcher race with the same token; every other client acts as itself.
fn agent_of(n: u32) -> AgentId {
    racer(if n < 4 { n / 2 } else { n } as usize)
}

async fn worker(race: Race, store: SurrealStore, n: u32, seed: u64, count: u32, tokens: Tokens) {
    let mut rng = fastrand::Rng::with_seed(seed.wrapping_add(u64::from(n)));
    let agent = agent_of(n);
    let wrong = ClaimToken::from_hex("0".repeat(64)).unwrap();
    for _ in 0..count {
        let id = rng.choice(race.tasks.iter()).unwrap();
        let key = (agent.clone(), id.clone());
        let held = tokens.lock().unwrap().get(&key).cloned();
        let op = random_op(&mut rng, &agent, held.as_ref().unwrap_or(&wrong));
        if let Some(Answer::Granted(Owner { token: Some(t), .. }, ..)) =
            race.call(n, &store, id, op).await
        {
            tokens.lock().unwrap().insert(key, t);
        }
    }
}

fn verify(history: &History<Call, Answer>, duplicate_edge: bool, id: &TaskId, seed: u64) {
    let model = LeaseLife::observed(history, duplicate_edge);
    check(&model, history).unwrap_or_else(|e| panic!("seed {seed}, {id}: {}", e.explain(history)));
}

async fn run_reaper(race: &Race, reaper: &SurrealStore, seed: u64, count: u32) {
    let mut rng = fastrand::Rng::with_seed(seed ^ 0x5eed);
    let mut used = std::collections::BTreeSet::new();
    for n in 0..count / 4 {
        let all = n % 4 == 3;
        // Regular passes alternate between landing on a recent exact lease deadline
        // (testing the `<=` boundary) and running ahead of the shared clock (listing
        // leases that concurrent workers can still renew just past `now`, testing the
        // per-task expiry re-check). The model judges each call by its own `now`, and
        // keys a regular pass by its `now`, so no two regular passes share one.
        let target = (!all && n % 4 == 0)
            .then(|| race.deadline.lock().unwrap().take())
            .flatten();
        let now = match target {
            Some(d) if used.insert(d) => {
                let _ = race.now();
                d
            }
            _ => {
                let mut ahead = if all || n % 4 == 0 {
                    SignedDuration::ZERO
                } else {
                    SignedDuration::from_secs(i64::from(rng.u8(10..=20)))
                };
                loop {
                    let now = race.now() + ahead;
                    if all || used.insert(now) {
                        break now;
                    }
                    ahead = SignedDuration::ZERO;
                }
            }
        };
        race.pass(reaper, all, now).await;
        tokio::task::yield_now().await;
    }
}

fn assert_coverage(parts: &BTreeMap<TaskId, History<Call, Answer>>, seed: u64) {
    assert!(
        parts
            .values()
            .any(|h| h.operations().iter().any(|p| matches!(
                p.input.op,
                Op::Expire { all: false }
            ) && matches!(
                p.completion,
                super::Completion::Returned {
                    output: Answer::Expired(_),
                    ..
                }
            ))),
        "seed {seed}: no lease reaped at its deadline"
    );
    assert!(
        parts
            .values()
            .any(|h| h
                .operations()
                .iter()
                .any(|pass| matches!(pass.input.op, Op::Expire { .. })
                    && h.operations().iter().any(|w| !matches!(
                        w.input.op,
                        Op::Expire { .. } | Op::Read
                    ) && pass
                        .returned_at()
                        .is_some_and(|end| w.invoked < end)
                        && w.returned_at().is_some_and(|end| pass.invoked < end)))),
        "seed {seed}: no worker overlapped a reaper pass on the same task"
    );
}

#[test]
fn lease_life_is_linearizable_through_expiry_passes() {
    run(|| async {
        let seed = std::env::var("MUSTER_LEASE_SEED")
            .map_or_else(|_| fastrand::u64(..), |s| s.parse().unwrap());
        eprintln!("MUSTER_LEASE_SEED={seed}");
        let Some((server, store)) = setup().await else {
            return;
        };
        let mut tasks = Vec::new();
        let target = create(&store, "duplicate target").await;
        for n in 0..16 {
            let id = create(&store, "lease race").await;
            if n % 2 == 0 {
                let edge = Link::new(LinkKind::Duplicates, id.clone(), target.clone()).unwrap();
                fresh(
                    store
                        .link(&at("mac:orch", Timestamp::now()), edge, &response)
                        .await
                        .unwrap(),
                );
            }
            tasks.push(id);
        }
        let race = Race::new(tasks);
        // Seed enough live leases that the first reaper pass has work even if the
        // store schedules the reaper before all the random clients.
        for id in race.tasks.iter() {
            assert!(matches!(
                race.call(98, &store, id, Op::Claim(racer(98), LEASES[0]))
                    .await,
                Some(Answer::Granted(..))
            ));
        }
        let count = scale().races;
        let reaper = super::client(&server).await;
        let worker_clients = clients(&server, 6).await;
        let started = std::time::Instant::now();
        let tokens = Tokens::default();
        let mut joins = tokio::task::JoinSet::new();
        for (n, client) in worker_clients.into_iter().enumerate() {
            joins.spawn(worker(
                race.clone(),
                client,
                u32::try_from(n).unwrap(),
                seed,
                count,
                tokens.clone(),
            ));
        }
        run_reaper(&race, &reaper, seed, count).await;
        while let Some(result) = joins.join_next().await {
            result.unwrap();
        }
        let calls = 6 * count + count / 4;
        let (busy, timed_out) = (
            race.busy.load(Ordering::Relaxed),
            race.timed_out.load(Ordering::Relaxed),
        );
        eprintln!(
            "lease race, seed {seed}: {calls} calls and passes in {:?}: \
             {busy} busy and {timed_out} past the deadline",
            started.elapsed()
        );
        assert!(
            (busy + timed_out) * 4 < calls,
            "seed {seed}: {busy} busy and {timed_out} past the deadline in {calls} calls"
        );
        for id in race.tasks.iter() {
            assert!(matches!(
                race.call(99, &store, id, Op::Read).await,
                Some(Answer::State(_))
            ));
        }
        let parts = race.log.history().split_by(|i| i);
        assert_coverage(&parts, seed);
        for (n, id) in race.tasks.iter().enumerate() {
            verify(&parts[id], n % 2 == 0, id, seed);
        }
    });
}

/// Hold the first reaper commit after the ordered candidate read. Both tasks were
/// due at that read, but the holder and launcher extend the second before its re-check.
#[test]
fn lease_life_rechecks_after_same_token_renewals() {
    run(|| async {
        let Some((server, direct)) = setup().await else {
            return;
        };
        let first = create(&direct, "first due").await;
        let second = create(&direct, "renew during pass").await;
        assert!(first < second);
        let race = Race::new(vec![first.clone(), second.clone()]);
        let claim = Op::Claim(agent_of(0), LEASES[0]);
        assert!(matches!(
            race.call(0, &direct, &first, claim.clone()).await,
            Some(Answer::Granted(..))
        ));
        let Some(Answer::Granted(owner, deadline, ..)) =
            race.call(0, &direct, &second, claim).await
        else {
            panic!("second task must be held")
        };
        let renew = Op::Renew(owner.token.unwrap(), LEASES[0]);

        let (_reaper_proxy, reaper_gate, reaper) = gated_client(&server).await;
        let (_holder_proxy, holder_gate, holder) = gated_client(&server).await;
        let pass = race.pass(&reaper, false, deadline);
        let renew_both = async {
            wait_for_commit(&reaper_gate).await;
            let renew_holder = race.call(0, &holder, &second, renew.clone());
            let renew_launcher = async {
                wait_for_commit(&holder_gate).await;
                let answer = race.call(1, &direct, &second, renew.clone()).await;
                // The holder can now conflict and retry against the launcher's write.
                holder_gate.release(2);
                answer
            };
            let (holder, launcher) = tokio::join!(renew_holder, renew_launcher);
            for answer in [holder, launcher] {
                let Some(Answer::Renewed(until, muster_core::RenewMode::Extended)) = answer else {
                    panic!("both renewals must extend the live claim")
                };
                assert!(deadline < until && until <= deadline + SignedDuration::from_secs(10));
            }
            reaper_gate.release(2);
        };
        tokio::join!(pass, renew_both);
        assert_eq!(reaper_gate.arrived(), 2, "reaper checked both candidates");
        assert_eq!(race.timed_out.load(Ordering::Relaxed), 0);
        assert_eq!(race.busy.load(Ordering::Relaxed), 0);
        for id in race.tasks.iter() {
            assert!(matches!(
                race.call(0, &direct, id, Op::Read).await,
                Some(Answer::State(_))
            ));
        }
        for (id, history) in race.log.history().split_by(|id| id) {
            check(&LeaseLife::observed(&history, false), &history)
                .unwrap_or_else(|e| panic!("{id}: {}", e.explain(&history)));
        }
    });
}

async fn gated_client(
    server: &super::ScratchServer,
) -> (FaultProxy, Arc<RequestGate>, SurrealStore) {
    let (proxy, gate) = FaultProxy::start_gated(server.addr(), Request::surreal_rpc("commit"))
        .await
        .unwrap();
    let mut options = super::as_user(server, server.musterd().unwrap());
    options.transaction_timeout = super::Duration::from_secs(30);
    options.endpoint = format!("ws://{}", proxy.address());
    let client = SurrealStore::open(options).await.unwrap();
    (proxy, gate, client)
}

async fn wait_for_commit(gate: &RequestGate) {
    tokio::time::timeout(super::Duration::from_secs(10), async {
        while gate.arrived() == 0 {
            tokio::time::sleep(super::Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("client reached commit");
}

/// Both writers end a live lease in the database. One reaps before its deadline;
/// the other handles a holder's release but leaves its token revivable. Each answer is
/// read back from what the writer stored, so the checker judges the store's effect.
#[test]
fn the_checker_rejects_premature_expiry_and_release_as_expired() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let db = by_hand(&server).await;
        for early in [true, false] {
            let id = create(&store, "broken expiry").await;
            let race = Race::new(vec![id.clone()]);
            let Some(Answer::Granted(owner, ..)) = race
                .call(0, &store, &id, Op::Claim(racer(0), LEASES[0]))
                .await
            else {
                panic!("setup claim")
            };
            let op = if early {
                Op::Expire { all: false }
            } else {
                Op::Release(owner.token.unwrap())
            };
            let pending = race.log.invoke(
                Client(1),
                (
                    id.clone(),
                    Call {
                        now: race.now(),
                        op,
                    },
                ),
            );
            db.query("UPDATE ONLY $task SET last_claim = { agent: claim.agent, token: claim.token, epoch: claim.epoch, ended: 'expired' }, claim = NONE, status = 'open', rev += 1 RETURN NONE")
                .bind(("task",task_record(&id))).await.unwrap().check().unwrap();
            let stored = State::from(&store.task(&id).await.unwrap());
            assert_eq!(stored.status, super::Status::Open);
            pending.returned(if early {
                // A pass reports a task whose claim it ended as expired.
                match (&stored.holder, &stored.last) {
                    (None, Some((h, ClaimEnd::Expired))) => Answer::Expired(h.agent.clone()),
                    _ => Answer::Kept,
                }
            } else {
                Answer::State(Box::new(stored))
            });
            let parts = race.log.history().split_by(|input| input);
            let part = &parts[&id];
            assert!(
                check(&LeaseLife::observed(part, false), part).is_err(),
                "accepted broken writer (early expiry = {early})"
            );
        }
    });
}
