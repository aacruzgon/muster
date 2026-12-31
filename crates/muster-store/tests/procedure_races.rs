//! The write-skew rows of docs/procedures.md, "Concurrency", each raced as P0.5 raced the bumps,
//! against a real `surreal start` (4.0.1) on SurrealKV, with the store signed in as `musterd`.
//! Those of docs/living-roadmap.md, "Contract and schema", are raced the same way, in
//! `procedure_races/roadmap.rs`.
//!
//! **A race.** Two writes that a rule forbids to both take effect as if neither saw the other
//! are each held inside their transaction after they have read, decided and written, until both
//! have ([`Gate`]). So both snapshots are from before either commit, every run. They write one
//! record in common, so one commits its first attempt and the other's conflicts; its retry sees
//! the first and is refused, or takes effect after it ([`order`]). Then the database is checked
//! against the rule itself, whichever came first.
//!
//! **Its control** is the same two writes with the shared record left out: written by hand, as
//! the store would write them but for that, each a single statement that checks what the store
//! checks, where a hand-written write can, and then writes ([`guarded`]). Both commit their
//! first attempt, in every run, which [`order`] calls the skew, and the database breaks the
//! rule. So each race can see what it is there to exclude.
//!
//! **What a control shows** depends on whether it keeps the rule when its two writes run one
//! after the other, in each order ([`Serial`]); each row says. Where it does in both, it breaks
//! the rule only by being raced. Where it does in one order or in neither, the hand-written side
//! leaves out a write the rule needs (the audit a detach closes, the claim's bump of the served
//! task), so it shows that two writes with nothing in common both commit. Where a store mutant
//! fails the race, docs/procedures.md, "Concurrency", says which and what it shows; for six
//! races no store mutant lets both writes commit, and their control is the evidence that the
//! race could see a skew. The store's own two writes keep the rule in every order, one after
//! the other too.
//!
//! The reaper's expiry has no `respond` to hold it, so there the other write is held while the
//! expiry runs to its commit.
//!
//! **A write given no answer**, busy because its conflicts outlasted the store's retries, or
//! past its deadline ([`gave_up`]), is sent again alone under the same key, as its caller may,
//! before the rule is checked: a rule is of two writes that were both answered. Busy is
//! accepted only beside a commit it could have met ([`order`]), and must have stored nothing
//! ([`taken`]). Every race ends with a run in which one writer is answered busy without being
//! sent, and one in which the other is, so that each test judges that answer on any machine.
//!
//! `MUSTER_CONCURRENCY_LONG=1` runs ten times as many. Each test skips, with a message, when
//! there is no `surreal` binary, unless `MUSTER_REQUIRE_SURREAL=1`, and then it fails.

#[path = "support/gate.rs"]
mod gate;
#[path = "support/gave_up.rs"]
mod gave_up;
#[path = "procedure_races/roadmap.rs"]
mod roadmap;
#[path = "support/runs.rs"]
mod runs;
#[path = "support/runtime.rs"]
mod runtime;

use std::collections::BTreeMap;
use std::sync::Arc;

use gate::{Attempts, Gate};
use gave_up::{GaveUp, GaveUps};
use jiff::Timestamp;
use muster_core::{Credential, DecisionAddressee, Link, Outcome, Run, RunEnd, Status, TaskId};
use muster_store::{
    ClaimGranted, CloseRequest, DecisionAnswer, DecisionQuestion, ProcedureStart, RoadmapWrite,
    StepRequest, Store, StoreError, StoreResult, StoredResponse, SurrealStore, WriteContext,
    Written,
};
use muster_testkit::surreal::{DATABASE, NAMESPACE, ScratchServer, Storage};
use runs::*;
use runtime::run;
use serde_json::{Value, json};
use surrealdb::Surreal;
use surrealdb::engine::any::{self, Any};
use surrealdb::opt::auth;

/// How many runs of each race, and of each control.
fn races() -> u32 {
    if std::env::var_os("MUSTER_CONCURRENCY_LONG").is_some_and(|v| v == "1") {
        250
    } else {
        25
    }
}

// ---------------------------------------------------------------------------------------------
// The two writes
// ---------------------------------------------------------------------------------------------

/// One of a race's writes.
#[derive(Debug, Clone)]
enum Act {
    Report(&'static str, Timestamp, StepRequest),
    Detach(TaskId),
    Claim(&'static str, TaskId),
    Close(CloseRequest),
    Reopen(TaskId),
    Release(&'static str, TaskId, Credential),
    /// The reaper's pass at an instant, or expire-all: what can't be held.
    Expire(Timestamp),
    ExpireAll,
    Raise(TaskId),
    Answer(TaskId, u32),
    Define(Value),
    Start(TaskId),
    /// A change to the plan, and the two older writes that move a task.
    Change(RoadmapWrite),
    Link(Link),
    Unlink(Link),
    /// A link that runs to its commit while the other write holds: for a write that locks what
    /// this one writes, and so gives way to it, where this one needn't give way.
    LinkMeanwhile(Link),
    /// A control's write by hand, as `musterd`'s user: one statement that checks, as the store
    /// does before it writes, and writes only if the check allows (see [`guarded`]).
    Hand(String),
}

impl Act {
    /// Who sends it and when, and its idempotency key.
    fn context(&self) -> WriteContext {
        match self {
            Self::Report(who, now, _) => when(who, *now),
            Self::Claim(who, _) | Self::Release(who, ..) => at(who),
            Self::Raise(_) => at(WORKER),
            Self::Answer(..) => at(PERSON),
            // The reaper's and a hand-written write take none.
            _ => at(ORCH),
        }
    }
}

/// A write and its context, fixed before it is first sent, so that sending it again sends the
/// same request.
type Sent = (Act, WriteContext);

fn sent((first, second): (Act, Act)) -> [Sent; 2] {
    [first, second].map(|what| {
        let ctx = what.context();
        (what, ctx)
    })
}

/// How a write is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sending {
    /// Beside the other, held at its gate.
    Racing,
    /// Not at all, and answered busy, as a write that lost every attempt is.
    ForcedBusy,
    /// With nothing beside it.
    Alone,
    /// Alone again, after it was given no answer.
    Again(GaveUp),
}

/// How a write ended, and how many times it decided to take effect and wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    Won(u32),
    Refused(u32, String),
    /// No answer to judge.
    GaveUp(GaveUp, u32),
}

/// The order a race's two answers show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Order {
    /// The first write committed first, and the second saw it.
    First,
    Second,
    /// Both committed their first attempt, on snapshots from before either: no order explains
    /// both.
    Skew,
    /// One gave up, so there are not two answers to order.
    Unjudged,
}

fn order(first: &Seen, second: &Seen) -> Order {
    match (first, second) {
        // Past a deadline, whatever the other says. Busy only beside the commit it lost to,
        // the other's first attempt: both were held until both had written.
        (Seen::GaveUp(GaveUp::TimedOut, _), _)
        | (_, Seen::GaveUp(GaveUp::TimedOut, _))
        | (Seen::GaveUp(GaveUp::Busy, _), Seen::Won(1))
        | (Seen::Won(1), Seen::GaveUp(GaveUp::Busy, _)) => Order::Unjudged,
        (Seen::Won(1), Seen::Won(1)) => Order::Skew,
        (Seen::Won(1), Seen::Won(_) | Seen::Refused(..)) => Order::First,
        (Seen::Won(_) | Seen::Refused(..), Seen::Won(1)) => Order::Second,
        other => panic!("no order gives these answers: {other:?}"),
    }
}

/// A `respond` that holds its write's first attempt at its gate.
fn holding<T>(attempts: &Arc<Attempts>) -> impl Fn(&T) -> StoredResponse + Send + Sync + use<T> {
    let attempts = Arc::clone(attempts);
    move |value| {
        attempts.wrote();
        response(value)
    }
}

/// Runs a write to its end, held at `gate` after it has written. A gate's `None` is for a write
/// that runs while the other holds.
#[expect(clippy::too_many_lines, reason = "one arm for each write a race makes")]
async fn act(
    store: SurrealStore,
    db: Surreal<Any>,
    (what, ctx): Sent,
    gate: Arc<Gate>,
    sending: Sending,
) -> Seen {
    if sending == Sending::ForcedBusy {
        gate.arrive();
        return Seen::GaveUp(GaveUp::Busy, 0);
    }
    let attempts = Attempts::new(Some(&gate));
    let a = &attempts;
    let done: StoreResult<()> = match what {
        Act::Report(_, _, request) => {
            let respond = holding(a);
            store
                .report_step(&ctx, request, &respond)
                .await
                .map(|w| taken(w, sending))
        }
        Act::Detach(task) => {
            let respond = holding(a);
            store
                .detach_procedure(&ctx, &task, "by hand", &respond)
                .await
                .map(|w| taken(w, sending))
        }
        Act::Claim(_, task) => {
            let respond = holding(a);
            store
                .claim(&ctx, by_id(&task), &respond)
                .await
                .map(|w| taken(w, sending))
        }
        Act::Close(request) => {
            let respond = holding(a);
            store
                .close(&ctx, request, &respond)
                .await
                .map(|w| taken(w, sending))
        }
        Act::Reopen(task) => {
            let respond = holding(a);
            let why = "again".to_owned();
            store
                .reopen(&ctx, &task, why, &respond)
                .await
                .map(|w| taken(w, sending))
        }
        Act::Release(_, task, credential) => {
            let Credential::Token(token) = credential else {
                panic!("a release needs a token")
            };
            let respond = holding(a);
            store
                .release(&ctx, &task, &token, None, &respond)
                .await
                .map(|w| taken(w, sending))
        }
        Act::Raise(task) => {
            let question = DecisionQuestion {
                question: "And this?".to_owned(),
                options: Vec::new(),
                to: DecisionAddressee::Person,
            };
            let respond = holding(a);
            store
                .raise_decision(&ctx, &task, &question, &respond)
                .await
                .map(|w| taken(w, sending))
        }
        Act::Answer(task, number) => {
            let answer = DecisionAnswer {
                number,
                answer: "yes".to_owned(),
                send_back: false,
                launcher: None,
            };
            let respond = holding(a);
            store
                .answer_decision(&ctx, &task, &answer, &respond)
                .await
                .map(|w| taken(w, sending))
        }
        Act::Define(definition) => {
            let definition = serde_json::from_value(definition).unwrap();
            let respond = holding(a);
            store
                .define_procedure(&ctx, &"uwb".parse().unwrap(), &definition, &respond)
                .await
                .map(|w| taken(w, sending))
        }
        Act::Start(task) => {
            let start = ProcedureStart {
                name: "pr".to_owned(),
                evidence: evidence(json!({"issue": 542})),
            };
            let respond = holding(a);
            store
                .start_procedure(&ctx, &task, &start, &respond)
                .await
                .map(|w| taken(w, sending))
        }
        Act::Change(write) => {
            let respond = holding(a);
            store
                .change_roadmap(&ctx, &write, &respond)
                .await
                .map(|w| taken(w, sending))
        }
        Act::Link(link) => {
            let respond = holding(a);
            store
                .link(&ctx, link, &respond)
                .await
                .map(|w| taken(w, sending))
        }
        Act::Unlink(link) => {
            let respond = holding(a);
            store
                .unlink(&ctx, link, &respond)
                .await
                .map(|w| taken(w, sending))
        }
        Act::Expire(_) | Act::ExpireAll => {
            gate.others(1).await;
            let ended = match what {
                Act::Expire(now) => store.expire_leases(now).await,
                _ => store.expire_all(t0()).await,
            };
            gate.arrive();
            return match ended {
                Ok(ended) => {
                    // Alone, the pass may find its claim ended already.
                    assert!(
                        sending != Sending::Racing || !ended.is_empty(),
                        "the pass ended no claim"
                    );
                    Seen::Won(1)
                }
                Err(e) => Seen::GaveUp(GaveUp::from_error(&e).expect("a give-up"), 1),
            };
        }
        Act::LinkMeanwhile(link) => {
            gate.others(1).await;
            let linked = store.link(&ctx, link, &response).await;
            gate.arrive();
            return match linked.map(|w| taken(w, sending)) {
                Ok(()) => Seen::Won(1),
                Err(e) => match GaveUp::from_error(&e) {
                    Some(gave_up) => Seen::GaveUp(gave_up, 1),
                    None => Seen::Refused(1, e.to_string()),
                },
            };
        }
        Act::Hand(sql) => {
            let tx = db.begin().await.unwrap();
            // The check is in the statement: when it refuses, nothing after it ran.
            if let Err(why) = tx.query(sql).await.unwrap().check() {
                tx.cancel().await.unwrap();
                attempts.finished();
                return Seen::Refused(1, why.to_string());
            }
            a.wrote();
            tx.commit().await.expect("nothing shared, so no conflict");
            return Seen::Won(a.calls());
        }
    };
    attempts.finished();
    let calls = attempts.calls();
    match done {
        Ok(()) => Seen::Won(calls),
        Err(e) => match GaveUp::from_error(&e) {
            Some(gave_up) => Seen::GaveUp(gave_up, calls),
            None if matches!(e, StoreError::Unavailable(_)) => panic!("{e:?}"),
            None => Seen::Refused(calls, e.to_string()),
        },
    }
}

/// A write that took effect, and did so by this send: a busy one stored nothing, so sending it
/// again is answered afresh. Only one past its deadline may have committed, and be answered
/// with its stored response.
fn taken<T: core::fmt::Debug>(written: Written<T>, sending: Sending) {
    if sending != Sending::Again(GaveUp::TimedOut) {
        let _ = fresh(written);
    }
}

// ---------------------------------------------------------------------------------------------
// A race, many times
// ---------------------------------------------------------------------------------------------

/// The server and a client for each side of a race.
struct Ring {
    server: ScratchServer,
    store: SurrealStore,
    sides: [(SurrealStore, Surreal<Any>); 2],
}

impl Ring {
    async fn new() -> Option<Self> {
        let (server, store) = setup_on(Storage::SurrealKv).await?;
        let sides = [
            (client(&server).await, by_hand(&server).await),
            (client(&server).await, by_hand(&server).await),
        ];
        Some(Self {
            server,
            store,
            sides,
        })
    }

    /// The two writes at once, each sent as `sending` says.
    async fn once(&self, writes: &[Sent; 2], sending: [Sending; 2]) -> (Seen, Seen) {
        let gate = Gate::new(2);
        // Each is a task of its own, since one holding at the gate blocks its task.
        let [first, second] = [0, 1].map(|side| {
            let (store, db) = self.sides[side].clone();
            let write = writes[side].clone();
            tokio::spawn(act(store, db, write, Arc::clone(&gate), sending[side]))
        });
        (first.await.unwrap(), second.await.unwrap())
    }

    /// One write on its side, held by nothing.
    async fn alone(&self, side: usize, write: Sent, sending: Sending) -> Seen {
        let gate = Gate::new(1);
        gate.arrive();
        let (store, db) = self.sides[side].clone();
        Box::pin(act(store, db, write, gate, sending)).await
    }

    /// The same two writes one after the other, each on its own side: the second sees all the
    /// first wrote.
    async fn serially(&self, first: Act, second: Act) -> (Seen, Seen) {
        let [first, second] = sent((first, second));
        let first = Box::pin(self.alone(0, first, Sending::Alone)).await;
        let second = Box::pin(self.alone(1, second, Sending::Alone)).await;
        (first, second)
    }

    /// Sends again, alone, each write that was given no answer (docs/concurrency.md, "Retries
    /// and timeouts"). `false` if one still has none, past its deadline again.
    async fn send_again(&self, writes: [Sent; 2], seen: &(Seen, Seen)) -> bool {
        let mut answered = true;
        for (side, (write, seen)) in writes.into_iter().zip([&seen.0, &seen.1]).enumerate() {
            let &Seen::GaveUp(why, _) = seen else {
                continue;
            };
            let again = Box::pin(self.alone(side, write, Sending::Again(why))).await;
            if let Seen::GaveUp(why, _) = again {
                assert_eq!(why, GaveUp::TimedOut, "busy with nothing else writing");
                answered = false;
            }
        }
        answered
    }
}

async fn by_hand(server: &ScratchServer) -> Surreal<Any> {
    let musterd = server.musterd().unwrap();
    let db = any::connect(format!("ws://{}", server.address()))
        .await
        .unwrap();
    db.signin(auth::Database {
        namespace: NAMESPACE.to_owned(),
        database: DATABASE.to_owned(),
        username: musterd.username.clone(),
        password: musterd.password.clone(),
    })
    .await
    .unwrap();
    db.use_ns(NAMESPACE).use_db(DATABASE).await.unwrap();
    db
}

/// What a row's rule is judged on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Judge {
    /// The store's two writes: the whole rule.
    Store,
    /// A control's two writes by hand. A control that leaves out a record its rule is about
    /// can't be judged on that part, and the row says so.
    Hand,
}

/// What a control's two writes do one after the other, in each order: the rule holds or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Serial {
    /// The first write, then the second.
    first_then_second: bool,
    /// The second, then the first.
    second_then_first: bool,
}

impl Serial {
    /// The control is serializable: it breaks the rule only when its writes overlap.
    const BOTH: Self = Self {
        first_then_second: true,
        second_then_first: true,
    };
    /// It breaks the rule even one after the other, and the row says what it does show.
    const NEITHER: Self = Self {
        first_then_second: false,
        second_then_first: false,
    };
}

/// A hand-written write that checks and then writes in one statement, as the store reads and
/// then writes in one transaction: it throws if `refuse` holds, and otherwise does `writes`.
/// The writes are of records the other write doesn't write, so two of them that read before
/// either commits both commit; one after the other, the second reads the first's.
fn guarded(refuse: &str, why: &str, writes: &str) -> Act {
    Act::Hand(format!(
        "IF {refuse} {{ THROW '{why}'; }} ELSE {{ {writes} }};"
    ))
}

/// Runs a race and its control, [`races`] times each. `scene` sets one run up, `real` gives the
/// store's two writes and `control` the two without the shared record. `kept` says whether the
/// database keeps the rule: always after the race, whatever its order, and never after the
/// control. Then each pair runs one after the other, in both orders: the store's always keeps
/// the rule, and the control's does as `serial` says, which is what it shows: a control that
/// keeps the rule one after the other breaks it only by being raced, so the shared write is
/// what excludes the race.
async fn race<S>(
    name: &str,
    scene: impl AsyncFn(&SurrealStore, u32) -> S,
    real: impl Fn(&S) -> (Act, Act),
    control: impl Fn(&S) -> (Act, Act),
    kept: impl AsyncFn(&Ring, &S, Judge) -> Result<(), String>,
    serial: Serial,
) -> BTreeMap<Order, u32> {
    let ring = Ring::new().await;
    let Some(ring) = ring else {
        return BTreeMap::new();
    };
    let runs = races();
    let (orders, gave_ups) = Box::pin(the_stores_races(&ring, name, &scene, &real, &kept)).await;
    let mut broken = 0;
    for n in runs..2 * runs {
        let scene = Box::pin(scene(&ring.store, n)).await;
        let writes = sent(control(&scene));
        let seen = ring.once(&writes, [Sending::Racing; 2]).await;
        let order = order(&seen.0, &seen.1);
        assert_eq!(order, Order::Skew, "{name}'s control, run {n}: {seen:?}");
        let why = kept(&ring, &scene, Judge::Hand).await;
        assert!(why.is_err(), "{name}'s control, run {n}, kept the rule");
        broken += 1;
    }
    let seen = Box::pin(one_after_the_other(
        &ring,
        name,
        2 * runs,
        &scene,
        &real,
        &control,
        &kept,
    ))
    .await;
    assert_eq!(seen, serial, "{name}'s control, one after the other");
    eprintln!(
        "{name}: {runs} races {orders:?}; the control broke the rule in {broken} of {runs}, and \
         one after the other it keeps it: {seen:?}"
    );
    gave_ups.report(name);
    orders
}

/// The store's two writes raced, [`races`] times as they fall and then once with each writer
/// forced busy: the database keeps the rule after every one. Gives the orders of the first
/// [`races`] and how often their writers gave up.
async fn the_stores_races<S>(
    ring: &Ring,
    name: &str,
    scene: &impl AsyncFn(&SurrealStore, u32) -> S,
    real: &impl Fn(&S) -> (Act, Act),
    kept: &impl AsyncFn(&Ring, &S, Judge) -> Result<(), String>,
) -> (BTreeMap<Order, u32>, GaveUps) {
    let runs = races();
    let mut orders = BTreeMap::new();
    let mut gave_ups = GaveUps::default();
    let mut forced_gave_ups = GaveUps::default();
    // The forced two take numbers past every other scene's, and aren't counted.
    let forced = [
        (2 * runs + 4, [Sending::ForcedBusy, Sending::Racing]),
        (2 * runs + 5, [Sending::Racing, Sending::ForcedBusy]),
    ];
    for (n, sending) in (0..runs).map(|n| (n, [Sending::Racing; 2])).chain(forced) {
        let scene = scene(&ring.store, n).await;
        let writes = sent(real(&scene));
        let seen = ring.once(&writes, sending).await;
        let gave_up = [&seen.0, &seen.1].into_iter().filter_map(|s| match s {
            Seen::GaveUp(why, _) => Some(*why),
            _ => None,
        });
        let counted = sending == [Sending::Racing; 2];
        let tally = if counted {
            &mut gave_ups
        } else {
            &mut forced_gave_ups
        };
        tally.count(gave_up).await;
        let order = order(&seen.0, &seen.1);
        assert_ne!(order, Order::Skew, "{name}, run {n}: {seen:?}");
        if ring.send_again(writes, &seen).await {
            if let Err(why) = kept(ring, &scene, Judge::Store).await {
                panic!("{name}, run {n}, {order:?}, {seen:?}: {why}");
            }
        } else {
            let late = |s: &Seen| matches!(s, Seen::GaveUp(GaveUp::TimedOut, _));
            assert!(
                late(&seen.0) || late(&seen.1),
                "{name}, run {n}, not judged: {seen:?}"
            );
        }
        if counted {
            *orders.entry(order).or_default() += 1;
        }
    }
    (orders, gave_ups)
}

/// Runs the store's two writes and then the control's one after the other, in each order the
/// row has, and says whether the control kept the rule in each. The store's must.
async fn one_after_the_other<S>(
    ring: &Ring,
    name: &str,
    mut at: u32,
    scene: &impl AsyncFn(&SurrealStore, u32) -> S,
    real: &impl Fn(&S) -> (Act, Act),
    control: &impl Fn(&S) -> (Act, Act),
    kept: &impl AsyncFn(&Ring, &S, Judge) -> Result<(), String>,
) -> Serial {
    let mut held = Vec::new();
    for judge in [Judge::Store, Judge::Hand] {
        for flipped in [false, true] {
            let scene = scene(&ring.store, at).await;
            at += 1;
            let (first, second) = if judge == Judge::Store {
                real(&scene)
            } else {
                control(&scene)
            };
            let (first, second) = if flipped {
                (second, first)
            } else {
                (first, second)
            };
            let seen = Box::pin(ring.serially(first, second)).await;
            let why = kept(ring, &scene, judge).await;
            if judge == Judge::Store {
                assert_eq!(
                    why,
                    Ok(()),
                    "{name}, one after the other, {flipped}: {seen:?}"
                );
            } else {
                held.push(why.is_ok());
            }
        }
    }
    Serial {
        first_then_second: held[0],
        second_then_first: held[1],
    }
}

/// The run of `task` as stored.
async fn stored_run(ring: &Ring, task: &TaskId) -> Run {
    run_of(&ring.store.task(task).await.unwrap()).clone()
}

/// The tasks spawned for `task`'s run, each with its round and status.
async fn spawned(ring: &Ring, task: &TaskId) -> Vec<(u64, String)> {
    let query = format!(
        "SELECT serves.round AS round, status FROM task WHERE serves.task = {} \
         ORDER BY round;",
        record(task)
    );
    let rows = ring.server.sql(&query).await.unwrap().swap_remove(0);
    let rows = rows.as_array().unwrap().iter();
    rows.map(|r| {
        (
            r["round"].as_u64().unwrap(),
            r["status"].as_str().unwrap().to_owned(),
        )
    })
    .collect()
}

/// How many events of `verb` `task` has.
async fn count(ring: &Ring, task: &TaskId, verb: &str) -> usize {
    let events = events(&ring.server, task).await;
    verbs(&events).iter().filter(|v| **v == verb).count()
}

/// The event a by-hand write records about `task`, past the places the store uses.
fn event(task: &TaskId, verb: &str, after: &str) -> String {
    format!(
        "CREATE event SET task = {}, task_rev = 1000, task_seq = 0, actor = 'mac:hand', \
         machine = 'mac', verb = '{verb}', after = {after}, at = time::now();",
        record(task)
    )
}

fn rule(kept: bool, broken: impl FnOnce() -> String) -> Result<(), String> {
    if kept { Ok(()) } else { Err(broken()) }
}

// ---------------------------------------------------------------------------------------------
// The scenes
// ---------------------------------------------------------------------------------------------

/// A run at `ci` for head 1.
async fn at_ci(store: &SurrealStore, _: u32) -> TaskId {
    let task = following(store, "race").await;
    let forced = with(passing(&task, "build", &sha(1)), Credential::Force);
    let _ = send(store, &at(WORKER), forced).await.unwrap();
    task
}

/// A run at `audit` for head 1, nobody holding the audit.
async fn audit_open(store: &SurrealStore, _: u32) -> (TaskId, TaskId) {
    let (task, _, audit) = at_audit(store, "race").await;
    (task, audit)
}

/// The same, with the audit held by [`AUDITOR`] for an hour.
async fn audit_held(store: &SurrealStore, n: u32) -> (TaskId, TaskId, ClaimGranted) {
    let (task, audit) = audit_open(store, n).await;
    let held = claim(store, AUDITOR, &audit).await;
    (task, audit, held)
}

/// The same, with nobody holding the run's task: an expiry then ends the audit's claim alone,
/// and the audit is all it can share with a change of the run.
async fn only_audit_held(store: &SurrealStore, n: u32) -> (TaskId, TaskId, ClaimGranted) {
    let task = at_ci(store, n).await;
    let audit = passed_ci(store, &task, &sha(1)).await;
    let held = claim(store, AUDITOR, &audit).await;
    (task, audit, held)
}

/// A hand-written pass of the audit, without a write of the spawned task: the run goes on to
/// `merge` and awaits nothing.
fn verdict_alone(task: &TaskId) -> Act {
    Act::Hand(format!(
        "UPDATE {} SET procedure.step = 'merge', procedure.awaits = NONE, rev += 1;",
        record(task)
    ))
}

/// A hand-written detach, without a write of the spawned task.
fn detach_alone(task: &TaskId) -> Act {
    Act::Hand(format!(
        "UPDATE {} SET procedure.ended = 'detached', procedure.awaits = NONE, rev += 1;",
        record(task)
    ))
}

/// A hand-written claim of the audit, without the bump of the task it serves.
fn claim_alone(audit: &TaskId, who: &str) -> Act {
    Act::Hand(format!(
        "UPDATE {} SET status = 'in_progress', claim_epoch += 1, rev += 1, claim = {{ \
         agent: '{who}', token: string::repeat('b', 64), epoch: claim_epoch + 1, \
         claimed_at: time::now(), lease_until: time::now() + 1h }};",
        record(audit)
    ))
}

/// The statement that closes every task spawned for `task` that isn't closed: what the store's
/// detach and new head write for the audits of the run they void.
fn close_spawned(task: &TaskId) -> String {
    format!(
        "UPDATE task SET status = 'closed', outcome = 'superseded', claim = NONE, \
         blocked = NONE, rev += 1 WHERE serves.task = {} AND status != 'closed';",
        record(task)
    )
}

/// A hand-written spawn of an audit for round 1: it refuses if `refuse` holds, and if an audit
/// is there already, as the store refuses a pass of a step that has passed.
fn spawn_audit(task: &TaskId, id: u32, refuse: &str) -> Act {
    let served = record(task);
    let refuse = format!(
        "{refuse} OR array::len(SELECT VALUE id FROM task WHERE serves.task = {served} \
         AND serves.step = 'audit' AND serves.round = 1) > 0"
    );
    let write = format!(
        "CREATE task:['uwb', {id}] SET project = project:uwb, title = 'Audit', \
         serves = {{ task: {served}, step: 'audit', round: 1 }};"
    );
    guarded(&refuse, "stale", &write)
}

// ---------------------------------------------------------------------------------------------
// The rows
// ---------------------------------------------------------------------------------------------

/// "Entering a `task` step creates one task", and "a step passes once": two reporters pass `ci`
/// at once. The second to commit finds its report accepted already, and one audit exists.
#[test]
fn two_passes_of_a_step_at_once_pass_it_once_and_spawn_one_task() {
    run(|| async {
        let pass = |task: &TaskId, who| Act::Report(who, t0(), passing(task, "ci", &sha(1)));
        race(
            "two passes of a step",
            at_ci,
            |task| (pass(task, ORCH), pass(task, SECOND)),
            // Each side spawns the audit unless it is there: the run they both move is left
            // out, so a spawn is the only thing the other can see.
            |task| {
                let spawn = |n: u32| spawn_audit(task, task.number.get() * 1000 + n, "false");
                (spawn(1), spawn(2))
            },
            async |ring, task, judge| {
                let audits = spawned(ring, task).await;
                rule(audits == [(1, "open".to_owned())], || {
                    format!("the audits: {audits:?}")
                })?;
                if judge == Judge::Hand {
                    // The run and its events are the shared record: the control writes neither.
                    return Ok(());
                }
                let run = stored_run(ring, task).await;
                rule(run.step == "audit" && run.awaits.is_some(), || {
                    format!("{run:?}")
                })?;
                // `build`'s and `ci`'s.
                let passes = count(ring, task, "step_passed").await;
                rule(passes == 2, || format!("{passes} passes"))
            },
            Serial::BOTH,
        )
        .await;
    });
}

/// "A step passes for the current head": `ci` passes for head 1 while head 2 is reported. If
/// the head is first, the pass is stale; if the pass is first, the head voids it.
#[test]
fn a_pass_meeting_a_new_head_never_stands_for_it() {
    run(|| async {
        race(
            "a pass and a new head",
            at_ci,
            |task| {
                (
                    Act::Report(ORCH, t0(), passing(task, "ci", &sha(1))),
                    Act::Report(SECOND, t0(), new_head(task, &sha(2))),
                )
            },
            // The pass spawns an audit while the head is the one it passes, and writes no run;
            // the new head writes the run (the head it moves) and closes the audits it voids.
            |task| {
                let served = record(task);
                let pass = spawn_audit(
                    task,
                    task.number.get() * 1000 + 1,
                    &format!(
                        "(SELECT VALUE procedure.head FROM ONLY {served}) != '{}'",
                        sha(1)
                    ),
                );
                let head = format!(
                    "UPDATE {served} SET procedure.head = '{}', rev += 1; {}",
                    sha(2),
                    close_spawned(task)
                );
                (pass, guarded("false", "", &head))
            },
            async |ring, task, _| {
                let run = stored_run(ring, task).await;
                rule(run.step == "ci" && !run.evidence.contains_key("ci"), || {
                    format!("head 2 is known and the run is at {}", run.step)
                })?;
                let open = spawned(ring, task).await;
                rule(open.iter().all(|(_, status)| status == "closed"), || {
                    format!("an audit of head 1 is left: {open:?}")
                })
            },
            Serial::BOTH,
        )
        .await;
    });
}

/// "A step passes": `ci` passes while the run is detached. Whichever is first, the run ends
/// detached and leaves no audit open.
#[test]
fn a_pass_meeting_a_detach_leaves_nothing_running() {
    run(|| async {
        race(
            "a pass and a detach",
            at_ci,
            |task| {
                (
                    Act::Report(ORCH, t0(), passing(task, "ci", &sha(1))),
                    Act::Detach(task.clone()),
                )
            },
            // The pass spawns an audit unless the run has ended, and writes no run; the detach
            // ends the run and closes what it spawned.
            |task| {
                let served = record(task);
                let pass = spawn_audit(
                    task,
                    task.number.get() * 1000 + 1,
                    &format!("(SELECT VALUE procedure.ended FROM ONLY {served}) IS NOT NONE"),
                );
                let detach = format!(
                    "UPDATE {served} SET procedure.ended = 'detached', procedure.awaits = NONE, \
                     rev += 1; {}",
                    close_spawned(task)
                );
                (pass, guarded("false", "", &detach))
            },
            async |ring, task, _| {
                let run = stored_run(ring, task).await;
                rule(run.ended == Some(RunEnd::Detached), || {
                    format!("detached, and the run is live at {}", run.step)
                })?;
                let open = spawned(ring, task).await;
                rule(open.iter().all(|(_, status)| status == "closed"), || {
                    format!("{open:?}")
                })
            },
            Serial::BOTH,
        )
        .await;
    });
}

/// "A step change and a claim": the run's task is claimed while its `work` step is passed by
/// force. A claim that is second is refused, since the run waits at `ci`; one that is first has
/// its holder among the authors.
#[test]
fn a_claim_meeting_a_forced_pass_is_an_authors_or_refused() {
    run(|| async {
        race(
            "a claim and a forced pass",
            async |store, _| following(store, "race").await,
            |task| {
                let forced = with(passing(task, "build", &sha(1)), Credential::Force);
                (
                    Act::Claim(WORKER, task.clone()),
                    Act::Report(ORCH, t0(), forced),
                )
            },
            // The claim waits if the run has left `build`, and writes its event and not the
            // run; the pass writes the run, and names the claimer among its authors if the
            // claim is there.
            |task| {
                let served = record(task);
                let told = format!("{{ status: 'in_progress', claim: {{ agent: '{WORKER}' }} }}");
                let claim = guarded(
                    &format!("(SELECT VALUE procedure.step FROM ONLY {served}) != 'build'"),
                    "waits",
                    &event(task, "claimed", &told),
                );
                let pass = format!(
                    "LET $claims = array::len(SELECT VALUE id FROM event WHERE task = {served} \
                     AND verb = 'claimed'); \
                     UPDATE {served} SET procedure.step = 'ci', rev += 1; \
                     IF $claims > 0 {{ UPDATE {served} SET procedure.authors += '{WORKER}'; }};"
                );
                (claim, Act::Hand(pass))
            },
            async |ring, task, _| {
                let run = stored_run(ring, task).await;
                let claimed = count(ring, task, "claimed").await == 1;
                let author = run.authors.contains(&agent(WORKER));
                rule(run.step == "ci" && claimed == author, || {
                    format!("claimed: {claimed}, an author: {author}")
                })
            },
            Serial::BOTH,
        )
        .await;
    });
}

/// "A spawned task's verdict and its own close": the audit passes while the orchestrator closes
/// it by force. A verdict that is second has lost its claim (exit 4) and moves nothing.
#[test]
fn a_verdict_meeting_the_close_of_its_task_needs_its_claim() {
    run(|| async {
        race(
            "a verdict and a close",
            audit_held,
            |(task, audit, held)| {
                let verdict = with(passing(task, "audit", &sha(1)), token(held));
                (
                    Act::Report(AUDITOR, t0(), verdict),
                    Act::Close(close(audit, Outcome::Wontfix, Credential::Force)),
                )
            },
            // The verdict moves the run if the audit is still open, and doesn't write the audit;
            // the close writes the audit, whether or not the run has moved.
            |(task, audit, _)| {
                let (served, audit) = (record(task), record(audit));
                let verdict = guarded(
                    &format!("(SELECT VALUE status FROM ONLY {audit}) = 'closed'"),
                    "its claim is lost",
                    &format!(
                        "UPDATE {served} SET procedure.step = 'merge', procedure.awaits = NONE, \
                         rev += 1;"
                    ),
                );
                let closed = format!(
                    "UPDATE {audit} SET status = 'closed', outcome = 'wontfix', claim = NONE, \
                     blocked = NONE, rev += 1;"
                );
                (verdict, Act::Hand(closed))
            },
            async |ring, (task, audit, _), _| {
                // Which was first shows in the audit's revision when it closed: a verdict that
                // counted wrote the audit before its close.
                let run = stored_run(ring, task).await;
                let audit = ring.store.task(audit).await.unwrap();
                let revs = audit.rev.get();
                let counted = run.step == "merge";
                rule(
                    audit.status() == Status::Closed && revs == if counted { 4 } else { 3 },
                    || format!("the run is at {}, the audit at rev {revs}", run.step),
                )
            },
            // A verdict by hand, which doesn't write the audit, leaves out the write that
            // makes a counted verdict show in the audit's revision: so a verdict before the
            // close breaks the rule here, and a close before it doesn't.
            Serial {
                first_then_second: false,
                second_then_first: true,
            },
        )
        .await;
    });
}

/// "An author can't claim the audit": an auditor of an earlier round, whose pushed head
/// somebody else reported, claims the new round's audit while it names itself the head's author
/// with its old token. Second, the claim is refused.
#[test]
fn an_author_naming_itself_never_claims_the_audit_after() {
    run(|| async {
        // The run, the new audit, and the author's claim of the old one.
        let scene = async |store: &SurrealStore, n: u32| {
            let (task, first, _) = audit_held(store, n).await;
            let old = store
                .task(&first)
                .await
                .unwrap()
                .claim()
                .unwrap()
                .token
                .clone();
            let _ = send(store, &at(ORCH), new_head(&task, &sha(2)))
                .await
                .unwrap();
            let audit = passed_ci(store, &task, &sha(2)).await;
            (task, audit, Credential::Token(old))
        };
        race(
            "an author's head and its claim",
            scene,
            |(task, audit, old)| {
                let named = with(new_head(task, &sha(2)), old.clone());
                (
                    Act::Claim(AUDITOR, audit.clone()),
                    Act::Report(AUDITOR, t0(), named),
                )
            },
            |(task, audit, old)| {
                let named = with(new_head(task, &sha(2)), old.clone());
                // The claim refuses an author, and writes the audit and not the served task.
                let refuse = format!(
                    "(SELECT VALUE procedure.authors FROM ONLY {}) CONTAINS '{AUDITOR}'",
                    record(task)
                );
                let Act::Hand(claim) = claim_alone(audit, AUDITOR) else {
                    unreachable!("a claim by hand")
                };
                (
                    guarded(&refuse, "an author", &claim),
                    Act::Report(AUDITOR, t0(), named),
                )
            },
            async |ring, (task, audit, _), _| {
                // A claim that was first bumped the task before its author joined.
                let events = events(&ring.server, task).await;
                let joined = events.last().unwrap();
                let authors = &joined["after"]["authors"];
                assert!(authors.as_array().unwrap().contains(&json!(AUDITOR)));
                let before = events[events.len() - 2]["task_rev"].as_u64().unwrap();
                let bumped = joined["task_rev"].as_u64().unwrap() == before + 2;
                let holds = ring.store.task(audit).await.unwrap().claim().is_some();
                rule(holds == bumped, || {
                    "an author claimed the audit, and its claim never met the run".to_owned()
                })
            },
            // The control's claim by hand refuses an author, but the head report that names
            // one writes the run, and refuses nothing the claim wrote: so the claim before
            // the head breaks the rule, whose test is the served task's bump.
            Serial {
                first_then_second: false,
                second_then_first: true,
            },
        )
        .await;
    });
}

/// "A void spawned task is never claimed": the run is detached, which voids the open audit,
/// while an auditor claims it. Second, the claim is refused and the audit is closed.
#[test]
fn a_claim_meeting_a_void_round_is_refused_or_told() {
    run(|| async {
        race(
            "a claim and a void round",
            audit_open,
            |(task, audit)| {
                (
                    Act::Claim(AUDITOR, audit.clone()),
                    Act::Detach(task.clone()),
                )
            },
            |(task, audit)| (claim_alone(audit, AUDITOR), detach_alone(task)),
            async |ring, (_, audit), _| {
                // Held only if the claim was first, and then the detach wrote the audit too:
                // created, claimed, bumped.
                let audit = ring.store.task(audit).await.unwrap();
                let (status, rev) = (audit.status(), audit.rev.get());
                rule(
                    status == Status::Closed || (status == Status::InProgress && rev == 3),
                    || format!("{status:?} at rev {rev}, and the detach never wrote it"),
                )
            },
            Serial::NEITHER,
        )
        .await;
    });
}

/// "A void spawned task is never reopened": an audit closed with no verdict is reopened while
/// the run is detached. The detach leaves a closed task alone, so only the reopen's bump of the
/// served task makes the two meet.
#[test]
fn a_reopen_meeting_a_void_round_leaves_no_open_task() {
    run(|| async {
        race(
            "a reopen and a void round",
            async |store, n| {
                let (task, audit) = audit_open(store, n).await;
                let closing = close(&audit, Outcome::Wontfix, Credential::NoToken);
                let _ = store.close(&at(ORCH), closing, &response).await.unwrap();
                (task, audit)
            },
            |(task, audit)| (Act::Reopen(audit.clone()), Act::Detach(task.clone())),
            // The store's own detach, beside a reopen that refuses a void round but doesn't
            // bump the served task: the detach, which leaves a closed audit alone, commits
            // beside it.
            |(task, audit)| {
                let reopen = guarded(
                    &format!(
                        "(SELECT VALUE procedure.ended FROM ONLY {}) IS NOT NONE",
                        record(task)
                    ),
                    "a void round",
                    &format!(
                        "UPDATE {} SET status = 'open', outcome = NONE, rev += 1;",
                        record(audit)
                    ),
                );
                (reopen, Act::Detach(task.clone()))
            },
            async |ring, (_, audit), _| {
                let status = ring.store.task(audit).await.unwrap().status();
                rule(status == Status::Closed, || {
                    format!("a void audit is {status:?}")
                })
            },
            Serial::BOTH,
        )
        .await;
    });
}

/// "A void spawned task isn't left unheld": its holder releases the audit while the run is
/// detached. Whichever is first, the audit ends closed.
#[test]
fn a_release_meeting_a_void_round_leaves_no_open_task() {
    run(|| async {
        race(
            "a release and a void round",
            audit_held,
            |(task, audit, held)| {
                (
                    Act::Release(AUDITOR, audit.clone(), token(held)),
                    Act::Detach(task.clone()),
                )
            },
            // The store's own release, beside a detach that doesn't write the audit.
            |(task, audit, held)| {
                (
                    Act::Release(AUDITOR, audit.clone(), token(held)),
                    detach_alone(task),
                )
            },
            async |ring, (_, audit, _), _| {
                let status = ring.store.task(audit).await.unwrap().status();
                rule(status == Status::Closed, || {
                    format!("a void audit is {status:?}")
                })
            },
            // The control's detach doesn't write the audit, so a release before it leaves the
            // audit open, which is not a detach the store makes.
            Serial {
                first_then_second: false,
                second_then_first: true,
            },
        )
        .await;
    });
}

/// The same, with the claim ended by the reaper and by expire-all: neither can be held, so the
/// detach holds while each runs.
#[test]
fn an_expiry_meeting_a_void_round_leaves_no_open_task() {
    run(|| async {
        for (name, expiry) in [
            ("an expiry and a void round", Act::Expire(later(7200))),
            ("expire-all and a void round", Act::ExpireAll),
        ] {
            let orders = race(
                name,
                only_audit_held,
                |(task, ..)| (expiry.clone(), Act::Detach(task.clone())),
                |(task, ..)| (expiry.clone(), detach_alone(task)),
                async |ring, (_, audit, _), _| {
                    let status = ring.store.task(audit).await.unwrap().status();
                    rule(status == Status::Closed, || {
                        format!("a void audit is {status:?}")
                    })
                },
                Serial {
                    first_then_second: false,
                    second_then_first: true,
                },
            )
            .await;
            assert!(!orders.contains_key(&Order::Second), "{orders:?}");
        }
    });
}

/// "A decision step passes only with none open": the last open decision is answered, which
/// passes the step, while another is raised. Second, the question is refused; first, the run
/// waits for its answer.
#[test]
fn a_question_meeting_the_last_answer_is_waited_for_or_refused() {
    run(|| async {
        race(
            "a question and the last answer",
            async |store, n| {
                let (task, audit, held) = audit_held(store, n).await;
                let question = DecisionQuestion {
                    question: "Which?".to_owned(),
                    options: Vec::new(),
                    to: DecisionAddressee::Person,
                };
                let ctx = at(WORKER);
                let asked = store.raise_decision(&ctx, &task, &question, &response);
                let _ = asked.await.unwrap();
                let verdict = with(passing(&task, "audit", &sha(1)), token(&held));
                let waiting = send(store, &at(AUDITOR), verdict).await.unwrap();
                assert_eq!(run_of(&waiting).step, "decisions");
                drop(audit);
                task
            },
            |task| (Act::Raise(task.clone()), Act::Answer(task.clone(), 1)),
            // The question refuses if the run has passed its decision step and doesn't write the
            // run; the answer passes the step only if no other question is open.
            |task| {
                let served = record(task);
                let told = "{ decisions: [{ n: 1, answered: false }, { n: 2, answered: false }] }";
                let ask = guarded(
                    &format!("(SELECT VALUE procedure.step FROM ONLY {served}) != 'decisions'"),
                    "too late",
                    &event(task, "decision_raised", told),
                );
                let open = format!(
                    "array::len(SELECT VALUE id FROM event WHERE task = {served} \
                     AND verb = 'decision_raised' AND after.decisions[1].n = 2) > 0"
                );
                let pass = format!(
                    "IF {open} {{ }} ELSE {{ UPDATE {served} SET procedure.step = 'merge', \
                     rev += 1; }};"
                );
                (ask, Act::Hand(pass))
            },
            async |ring, task, _| {
                let run = stored_run(ring, task).await;
                // The scene's question, and the race's if it was taken.
                let asked = count(ring, task, "decision_raised").await == 2;
                rule(asked == (run.step == "decisions"), || {
                    format!("another question: {asked}, and the run is at {}", run.step)
                })
            },
            Serial::BOTH,
        )
        .await;
    });
}

/// "A step under a claim token and that claim's expiry": an auditor whose lease has run out
/// gives its verdict while the reaper ends its claim. The verdict's retry revives the claim, so
/// the void audit is still held, by the one who will close it.
#[test]
fn a_verdict_meeting_its_claims_expiry_keeps_the_claim() {
    run(|| async {
        let orders = race(
            "a verdict and its claim's expiry",
            only_audit_held,
            |(task, _, held)| {
                let verdict = with(passing(task, "audit", &sha(1)), token(held));
                (
                    Act::Expire(later(7200)),
                    Act::Report(AUDITOR, later(7200), verdict),
                )
            },
            |(task, ..)| (Act::Expire(later(7200)), verdict_alone(task)),
            async |ring, (task, audit, held), _| {
                let run = stored_run(ring, task).await;
                assert_eq!(run.step, "merge");
                let audit = ring.store.task(audit).await.unwrap();
                // Held by the one who will close it. If the verdict came first, the reaper
                // ends the lapsed claim and closes the audit, which no run waits for any more.
                // That is as safe; the race never has it, since its expiry is always first.
                rule(
                    audit.status() == Status::Closed
                        || audit.claim().is_some_and(|claim| claim.token == held.token),
                    || {
                        format!(
                            "the void audit is {:?}, and nobody holds it",
                            audit.status()
                        )
                    },
                )
            },
            // The control's verdict doesn't look at the claim. After an expiry that has ended
            // it, the audit is left unheld; before one, the expiry finds the run past the audit
            // and closes it.
            Serial {
                first_then_second: false,
                second_then_first: true,
            },
        )
        .await;
        assert!(!orders.contains_key(&Order::Second), "{orders:?}");
    });
}

/// "A definition's next version": two defines of one name. Both create the next version's
/// record, so one conflicts and takes the number after.
#[test]
fn two_defines_of_one_name_take_a_version_each() {
    run(|| async {
        let named = |n: &u32| {
            let mut definition = pr();
            definition["name"] = json!(format!("race-{n}"));
            Act::Define(definition)
        };
        race(
            "two defines of a name",
            async |_, n| n,
            |n| (named(n), named(n)),
            // The same record but for its key, which isn't the project's, name's and version's:
            // each takes the number after the highest it reads.
            |n| {
                let define = |key: &str| {
                    Act::Hand(format!(
                        "LET $next = (SELECT VALUE version FROM procedure WHERE name = 'race-{n}' \
                         ORDER BY version DESC LIMIT 1)[0] ?? 0; \
                         CREATE procedure:['uwb', 'race-{n}', '{key}'] SET project = project:uwb, \
                         name = 'race-{n}', version = $next + 1, definition = {{}}, \
                         defined_by = 'mac:hand', defined_at = time::now();"
                    ))
                };
                (define("a"), define("b"))
            },
            async |ring, n, _| {
                let query = format!("SELECT VALUE version FROM procedure WHERE name = 'race-{n}';");
                let mut versions = ring.server.sql(&query).await.unwrap().swap_remove(0);
                let versions = versions.as_array_mut().unwrap();
                versions.sort_by_key(Value::as_u64);
                rule(*versions == [json!(1), json!(2)], || {
                    format!("{versions:?}")
                })
            },
            Serial::BOTH,
        )
        .await;
    });
}

/// "A run pins one version": a start that read version `n` commits beside a define of the next,
/// without a conflict, and its run keeps the version it read. There is nothing to exclude, so
/// there is no control, and neither write may be answered busy: there is nothing to lose to.
#[test]
fn a_start_meeting_a_define_keeps_the_version_it_read() {
    run(|| async {
        let Some(ring) = Ring::new().await else {
            return;
        };
        for n in 1..=races() {
            let task = create(&ring.store, "race").await;
            let writes = sent((Act::Start(task.clone()), Act::Define(pr())));
            let seen = ring.once(&writes, [Sending::Racing; 2]).await;
            assert_eq!(seen, (Seen::Won(1), Seen::Won(1)), "run {n}");
            assert_eq!(stored_run(&ring, &task).await.version, n);
        }
    });
}

#[test]
fn the_order_names_who_came_first_and_the_skew() {
    let refused = || Seen::Refused(1, "stale".to_owned());
    assert_eq!(order(&Seen::Won(1), &Seen::Won(2)), Order::First);
    assert_eq!(order(&Seen::Won(1), &refused()), Order::First);
    assert_eq!(order(&Seen::Won(3), &Seen::Won(1)), Order::Second);
    assert_eq!(order(&refused(), &Seen::Won(1)), Order::Second);
    assert_eq!(order(&Seen::Won(1), &Seen::Won(1)), Order::Skew);
    let busy = Seen::GaveUp(GaveUp::Busy, 4);
    assert_eq!(order(&busy, &Seen::Won(1)), Order::Unjudged);
    assert_eq!(order(&Seen::Won(1), &busy), Order::Unjudged);
    let late = Seen::GaveUp(GaveUp::TimedOut, 1);
    assert_eq!(order(&late, &busy), Order::Unjudged);
}

/// Busy means a conflict, and a conflict means the other committed.
#[test]
#[should_panic(expected = "no order gives these answers")]
fn busy_beside_no_commit_is_no_answer() {
    let busy = Seen::GaveUp(GaveUp::Busy, 4);
    let _ = order(&busy, &busy);
}

/// Nor beside a commit that itself met another's: whatever that lost to was the busy one's.
#[test]
#[should_panic(expected = "no order gives these answers")]
fn busy_beside_a_retried_commit_is_no_answer() {
    let busy = Seen::GaveUp(GaveUp::Busy, 4);
    let _ = order(&busy, &Seen::Won(2));
}

/// TEMPORARY: runs a test of this binary with each mistake planted, and says how it ended.
#[test]
fn zz_planted_mistakes() {
    let mut told = String::new();
    for (planted, test) in [
        ("locks", "roadmap::two_moves_never_close_a_ring_together"),
        (
            "locks",
            "roadmap::a_move_and_a_link_never_close_a_ring_together",
        ),
        (
            "locks",
            "roadmap::a_replaced_epic_closes_over_no_work_put_far_under_it",
        ),
        ("parents", "roadmap::two_moves_into_one_gap_get_two_ranks"),
        ("rank", "roadmap::an_unlinked_task_keeps_no_rank"),
        (
            "root_of",
            "roadmap::a_root_named_while_it_is_linked_under_another_has_no_parent",
        ),
        (
            "root_rev",
            "roadmap::a_root_named_while_it_is_linked_under_another_has_no_parent",
        ),
    ] {
        let exe = std::env::current_exe().unwrap();
        let ran = std::process::Command::new(exe)
            .args(["--exact", test, "--nocapture"])
            .env("PLANTED", planted)
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&ran.stderr).into_owned();
        let lines: Vec<&str> = out.lines().collect();
        let at = lines
            .iter()
            .position(|l| l.contains("panicked at"))
            .unwrap_or(0);
        let some: Vec<String> = lines
            .iter()
            .skip(at)
            .take(4)
            .map(|l| l.chars().take(300).collect())
            .collect();
        told += &format!(
            "PLANTED {planted} in {test}: caught {}\n{}\n",
            !ran.status.success(),
            some.join("\n")
        );
    }
    panic!("{told}");
}
