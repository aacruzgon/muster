//! Real-store clients and negative controls for the whole-lease model.
use super::{
    Client, Credential, GaveUp, History, Lease, Link, LinkKind, Outcome, Recorder, SignedDuration,
    Store, StoreError, StoreResult, SurrealStore, Task, TaskId, Timestamp, at, by_hand, by_id,
    check, clients, create, fresh, racer, response, run, scale, setup, task_record,
};
use muster_core::{AgentId, BlockedOn, ClaimToken};
use muster_store::{BlockRequest, CloseRequest, WriteContext, Written};
use muster_testkit::history::lease::{Answer, Call, LEASE, LeaseLife, Op, Owner, State};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

type Log = Recorder<(TaskId, Call), Answer>;

fn state(w: Written<Task>) -> Answer {
    Answer::State(Box::new(State::from(&fresh(w))))
}

async fn request(
    store: &SurrealStore,
    id: &TaskId,
    ctx: &WriteContext,
    op: &Op,
) -> StoreResult<Answer> {
    let lease = Lease::new(LEASE).unwrap();
    match op {
        Op::Claim(agent) => {
            let mut req = by_id(id);
            req.lease = lease;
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
        Op::Renew(t) => {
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
}

impl Race {
    fn now(&self) -> Timestamp {
        Timestamp::UNIX_EPOCH
            + SignedDuration::from_secs(5 * i64::from(self.clock.fetch_add(1, Ordering::Relaxed)))
    }

    async fn call(&self, n: u32, store: &SurrealStore, id: &TaskId, op: Op) -> Option<Answer> {
        let ctx = at(&racer(n as usize).to_string(), self.now());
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
            Err(StoreError::Busy) => Answer::Busy,
            Err(e) if GaveUp::from_error(&e) == Some(GaveUp::TimedOut) => {
                pending.unknown();
                return None;
            }
            Err(e) => panic!("{op:?}: {e}"),
        };
        pending.returned(answer.clone());
        Some(answer)
    }

    async fn pass(&self, store: &SurrealStore, all: bool) {
        let now = self.now();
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
    match rng.u8(0..16) {
        0..=4 => Op::Claim(agent.clone()),
        5..=7 => Op::Renew(token.clone()),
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
        _ => Op::Reopen,
    }
}

async fn worker(race: Race, store: SurrealStore, n: u32, seed: u64, count: u32) {
    let mut rng = fastrand::Rng::with_seed(seed.wrapping_add(u64::from(n)));
    let mut tokens = BTreeMap::new();
    let wrong = ClaimToken::from_hex("0".repeat(64)).unwrap();
    for _ in 0..count {
        let id = rng.choice(race.tasks.iter()).unwrap();
        let op = random_op(
            &mut rng,
            &racer(n as usize),
            tokens.get(id).unwrap_or(&wrong),
        );
        if let Some(Answer::Granted(Owner { token: Some(t), .. }, ..)) =
            race.call(n, &store, id, op).await
        {
            tokens.insert(id.clone(), t);
        }
    }
}

fn verify(history: &History<Call, Answer>, duplicate_edge: bool, id: &TaskId, seed: u64) {
    let model = LeaseLife::observed(history, duplicate_edge);
    check(&model, history).unwrap_or_else(|e| panic!("seed {seed}, {id}: {}", e.explain(history)));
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
        let race = Race {
            log: Log::new(),
            tasks: Arc::new(tasks),
            clock: Arc::default(),
        };
        // Seed enough live leases that the first reaper pass has work even if the
        // store schedules the reaper before all the random clients.
        for id in race.tasks.iter() {
            assert!(matches!(
                race.call(98, &store, id, Op::Claim(racer(98))).await,
                Some(Answer::Granted(..))
            ));
        }
        let count = scale().races;
        let mut joins = tokio::task::JoinSet::new();
        for (n, client) in clients(&server, 6).await.into_iter().enumerate() {
            joins.spawn(worker(
                race.clone(),
                client,
                u32::try_from(n).unwrap(),
                seed,
                count,
            ));
        }
        let reaper = super::client(&server).await;
        for n in 0..count / 4 {
            race.pass(&reaper, n % 4 == 3).await;
            tokio::task::yield_now().await;
        }
        while let Some(result) = joins.join_next().await {
            result.unwrap();
        }
        for id in race.tasks.iter() {
            assert!(matches!(
                race.call(99, &store, id, Op::Read).await,
                Some(Answer::State(_))
            ));
        }
        let parts = race.log.history().split_by(|i| i);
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
                .any(|h| h.operations().iter().any(|pass| matches!(
                    pass.input.op,
                    Op::Expire { .. }
                ) && h.operations().iter().any(
                    |w| !matches!(w.input.op, Op::Expire { .. } | Op::Read)
                        && pass.returned_at().is_some_and(|end| w.invoked < end)
                        && w.returned_at().is_some_and(|end| pass.invoked < end)
                ))),
            "seed {seed}: no worker overlapped a reaper pass on the same task"
        );
        for (n, id) in race.tasks.iter().enumerate() {
            verify(&parts[id], n % 2 == 0, id, seed);
        }
    });
}

/// Both writers end a live lease in the database. One reaps before its deadline;
/// the other handles a holder's release but leaves its token revivable.
#[test]
fn the_checker_rejects_premature_expiry_and_release_as_expired() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let db = by_hand(&server).await;
        for early in [true, false] {
            let id = create(&store, "broken expiry").await;
            let race = Race {
                log: Log::new(),
                tasks: Arc::new(vec![id.clone()]),
                clock: Arc::default(),
            };
            let Some(Answer::Granted(owner, ..)) =
                race.call(0, &store, &id, Op::Claim(racer(0))).await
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
                Answer::Expired(owner.agent)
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
