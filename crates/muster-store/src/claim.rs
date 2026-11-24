//! Claims: claim, renew, release, the reaper's expiry and `musterd admin expire-all`, with
//! `claim_epoch`, `last_claim` and how it ended, as `muster-core` decides them. Roadmap task
//! **S4**.
//!
//! Each operation reads the task, and the facts its decision needs, inside its own transaction,
//! asks `muster-core` for the decision ([`decide_claim`], [`decide_renewal`],
//! [`decide_holder_action`], [`decide_expiry`], [`decide_expire_all`]) and writes what the
//! decision says, `last_claim` included, as given: this module holds no lifecycle rule.
//!
//! - **Conflicts.** Every write here writes the task record and bumps its `rev`, so two claims,
//!   a claim and a renewal, or a release and a renewal of one task conflict, and the retry
//!   reads the winner's commit (docs/concurrency.md). A claim reads the task's blockers and its
//!   parent in its own transaction, so a `link a blocks b`, `reopen a` or `block a`, which bump
//!   `b`'s `rev`, conflicts with a claim of `b`, and the claim's retry sees the new blocker.
//! - **The token.** A new claim's token is 32 bytes from the operating system's CSPRNG
//!   (`getrandom`), written as 64 lowercase hex digits: `musterd` generates it, as
//!   [`ClaimToken`] says, not SurrealDB, whose `rand::*` functions turn predictable when its
//!   server runs with `SURREAL_RAND_SEED` set. It is stored as `task.claim.token` (and
//!   `last_claim.token` once the claim ends) and returned to the claimer, whose answer
//!   `musterd` keeps in the idempotency record;
//!   no event, log line, error or `Debug` carries it ([`ClaimToken`]'s `Debug` is redacted). It
//!   binds as `$claim_token`, never `$token` ([`crate::surreal`]'s `Param`).
//! - **Events.** Each commit's events about a task carry the task's new `rev` as `task_rev`
//!   and count from 0 as `task_seq`. `before` and `after` are each built as one
//!   `serde_json::Value` and bound whole, so a JSON `null` would be stored as `NULL`; the
//!   snapshots name a claim by its agent, epoch and lease end only. Events `musterd` makes
//!   itself, the reaper's and expire-all's, have the actor `reaper` or `admin` and the machine
//!   [`crate::SERVER_MACHINE`]; every other event is the requesting agent's.
//! - **Claiming the next ready task** reads the candidates in `ready`'s order (priority, age,
//!   id) inside the claim's transaction, judges each with [`assess`], and claims the first
//!   ready one. A conflict retries the whole transaction under the one retry policy, and the
//!   retry reads the candidates again, so it moves on past a task lost to the race.

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    Claim, ClaimDecision, ClaimMode, ClaimToken, Credential, EventVerb, ExpiryDecision,
    HolderAction, HolderDecision, LastClaim, Lease, LeaseLost, LeasePolicy, NotReady, ProjectKey,
    Readiness, ReadinessFacts, RenewDecision, RenewMode, Repeat, Status, SystemActor, Task, TaskId,
    TaskNumber, TaskState, assess, decide_claim, decide_expire_all, decide_expiry,
    decide_holder_action, decide_renewal,
};
use serde_json::{Map, Value as Json, json};
use surrealdb::types::{Array, Datetime, Object, RecordId, SurrealValue, Value};

use crate::surreal::{Fail, Param, SERVER_MACHINE, Stmt, SurrealStore, Tx, to_datetime};
use crate::{
    ClaimGranted, ClaimRequest, ClaimTarget, ExpiredLease, Missing, NewNote, ReadyQuery, Renewed,
    Respond, StoreError, StoreResult, WriteContext, Written,
};

const TASK: Param = Param::new("task");
const PROJECT: Param = Param::new("project");
const LABELS: Param = Param::new("labels");
const PAGE: Param = Param::new("page");
const START: Param = Param::new("start");
const NOW: Param = Param::new("now");
const AGENT: Param = Param::new("agent");
const CLAIM_TOKEN: Param = Param::new("claim_token");
const EPOCH: Param = Param::new("epoch");
const CLAIMED_AT: Param = Param::new("claimed_at");
const LEASE_UNTIL: Param = Param::new("lease_until");
const LAST_CLAIM: Param = Param::new("last_claim");
const CLAIM_EPOCH: Param = Param::new("claim_epoch");
const REV: Param = Param::new("rev");
const TASK_REV: Param = Param::new("task_rev");
const TASK_SEQ: Param = Param::new("task_seq");
const ACTOR: Param = Param::new("actor");
const MACHINE: Param = Param::new("machine");
const VERB: Param = Param::new("verb");
const BEFORE_FIELDS: Param = Param::new("before_fields");
const AFTER_FIELDS: Param = Param::new("after_fields");
const AT: Param = Param::new("at");
const AUTHOR: Param = Param::new("author");
const KIND: Param = Param::new("kind");
const BODY: Param = Param::new("body");

/// A task with the facts readiness needs beside it: the statuses of the tasks that block it
/// (`<-blocks<-task`) and its parent's deferral (`<-parent_of<-task`, at most one), read in
/// the same statement, so in the same snapshot.
const LOAD: &str = "SELECT *, <-blocks<-task.status AS blocker_statuses, \
    <-parent_of<-task.defer_until AS parent_defer FROM ONLY $task";

/// The candidates of a claim of the next ready task, a page at a time, in `ready`'s order:
/// what [`assess`] could call ready (statuses `open` and `in_progress`, no epics, every label),
/// each with its facts and its key.
const CANDIDATES_IN_PROJECT: &str = "SELECT *, record::id(id) AS key, \
    <-blocks<-task.status AS blocker_statuses, <-parent_of<-task.defer_until AS parent_defer \
    FROM task WHERE project = $project AND status IN ['open', 'in_progress'] \
    AND kind != 'epic' AND labels CONTAINSALL $labels \
    ORDER BY priority, created_at, id LIMIT $page START $start";
const CANDIDATES_EVERYWHERE: &str = "SELECT *, record::id(id) AS key, \
    <-blocks<-task.status AS blocker_statuses, <-parent_of<-task.defer_until AS parent_defer \
    FROM task WHERE status IN ['open', 'in_progress'] \
    AND kind != 'epic' AND labels CONTAINSALL $labels \
    ORDER BY priority, created_at, id LIMIT $page START $start";

/// How many candidates one page of a claim of the next ready task reads.
const CANDIDATE_PAGE: i64 = 50;

/// The tasks whose lease ran out by `$now`: the reaper's pass, before it decides each again in
/// a transaction of its own. A lease ends at, not after, `lease_until`.
const DUE: &str = "SELECT record::id(id) AS key FROM task \
    WHERE status = 'in_progress' AND claim.lease_until <= $now ORDER BY id";

/// Every task that holds a claim, for expire-all, with its key.
const HELD: &str = "SELECT *, record::id(id) AS key FROM task \
    WHERE status = 'in_progress' ORDER BY id";

const PROJECT_EXISTS: &str = "SELECT VALUE id FROM ONLY $project";

/// The task holds this claim: `in_progress`, the claim written field by field so its token
/// binds as `$claim_token`.
const HOLD: &str = "UPDATE ONLY $task SET status = 'in_progress', claim = { agent: $agent, \
    token: $claim_token, epoch: $epoch, claimed_at: $claimed_at, lease_until: $lease_until }, \
    last_claim = $last_claim, claim_epoch = $claim_epoch, rev = $rev RETURN NONE";
/// The task's claim ended: `open`, with no claim.
const FREE: &str = "UPDATE ONLY $task SET status = 'open', claim = NONE, \
    last_claim = $last_claim, claim_epoch = $claim_epoch, rev = $rev RETURN NONE";
/// Only `last_claim` changed: the holder released a claim the reaper had already ended.
const MARK: &str = "UPDATE ONLY $task SET last_claim = $last_claim, claim_epoch = $claim_epoch, \
    rev = $rev RETURN NONE";

const EVENT: &str = "CREATE event SET task = $task, task_rev = $task_rev, task_seq = $task_seq, \
    actor = $actor, machine = $machine, verb = $verb, before = $before_fields, \
    after = $after_fields, at = $at RETURN NONE";

const NOTE: &str = "CREATE note SET task = $task, author = $author, kind = $kind, body = $body, \
    created_at = $at RETURN NONE";

// ---------------------------------------------------------------------------------------------
// The operations
// ---------------------------------------------------------------------------------------------

/// [`crate::Store::claim`]: the task named, or the first ready task of the query, decided by
/// [`decide_claim`].
pub(crate) async fn claim(
    store: &SurrealStore,
    ctx: &WriteContext,
    request: ClaimRequest,
    respond: Respond<'_, ClaimGranted>,
) -> StoreResult<Written<ClaimGranted>> {
    let request = &request;
    let body = |tx: Tx| async move {
        let result = async {
            let by = Commit::agent(ctx)?;
            match &request.target {
                ClaimTarget::Task(id) => {
                    let loaded = load(&tx, id).await?;
                    claim_one(&tx, &by, &ctx.agent, loaded, request.lease).await
                }
                ClaimTarget::NextReady(query) => {
                    let loaded = first_ready(&tx, query, ctx.now).await?;
                    claim_one(&tx, &by, &ctx.agent, loaded, request.lease).await
                }
            }
        }
        .await;
        (tx, result)
    };
    // A claim of the next ready task moves on to the next candidate on each conflict, and
    // tries up to 5 (docs/concurrency.md, step 4); a claim by id has the one retry policy.
    match request.target {
        ClaimTarget::Task(_) => store.write_once(ctx, respond, body).await,
        ClaimTarget::NextReady(_) => store.write_once_next_ready(ctx, respond, body).await,
    }
}

/// [`crate::Store::renew`]: decided by [`decide_renewal`] with the lease the request asks for.
pub(crate) async fn renew(
    store: &SurrealStore,
    ctx: &WriteContext,
    task: &TaskId,
    token: &ClaimToken,
    lease: Lease,
    respond: Respond<'_, Renewed>,
) -> StoreResult<Written<Renewed>> {
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                let by = Commit::agent(ctx)?;
                let loaded = load(&tx, task).await?;
                renew_one(&tx, &by, loaded, token, lease).await
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::release`]: decided by [`decide_holder_action`], with the note, if any, in
/// the same commit.
pub(crate) async fn release(
    store: &SurrealStore,
    ctx: &WriteContext,
    task: &TaskId,
    token: &ClaimToken,
    note: Option<NewNote>,
    respond: Respond<'_, Task>,
) -> StoreResult<Written<Task>> {
    let note = &note;
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                let by = Commit::agent(ctx)?;
                let loaded = load(&tx, task).await?;
                let mut place = release_one(&tx, &by, loaded, token).await?;
                if let Some(note) = note {
                    add_note(&tx, &by, &mut place, &ctx.agent, note).await?;
                }
                Ok(load(&tx, task).await?.task)
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::expire_leases`], the reaper's pass: the tasks whose lease ran out by `now`
/// are listed in one read, then each is read again and decided by [`decide_expiry`] in a
/// transaction of its own, so one conflict never undoes the pass. A task the decision keeps
/// (renewed or ended since the list was read) isn't written. A task whose transaction stays
/// busy past the retries is left for the next pass, and the pass goes on; any other failure
/// ends it, with what it ended so far committed.
pub(crate) async fn expire_leases(
    store: &SurrealStore,
    now: Timestamp,
) -> StoreResult<Vec<ExpiredLease>> {
    let due: Vec<TaskId> = store
        .read(|tx| async move {
            let result = async {
                let mut res = tx.run(Stmt::new(DUE).bind(NOW, to_datetime(now)?)).await?;
                let rows: Vec<Json> = res.take(0)?;
                rows.into_iter().map(|row| key_of(&row)).collect()
            }
            .await;
            (tx, result)
        })
        .await?;
    let mut ended = Vec::new();
    for id in &due {
        let one = store
            .write(|tx| async move {
                let result = async {
                    let by = Commit::system(SystemActor::Reaper, now)?;
                    let loaded = load(&tx, id).await?;
                    let decision = decide_expiry(&loaded.task, now);
                    expire(&tx, &by, &loaded.task, decision).await
                }
                .await;
                (tx, result)
            })
            .await;
        match one {
            Ok(found) => ended.extend(found),
            Err(StoreError::Busy) => {
                tracing::warn!(task = %id, "the reaper's expiry stayed busy; left for the next pass");
            }
            Err(e) => return Err(e),
        }
    }
    Ok(ended)
}

/// [`crate::Store::expire_all`], `musterd admin expire-all`: every task that holds a claim,
/// decided by [`decide_expire_all`], in one transaction.
pub(crate) async fn expire_all(
    store: &SurrealStore,
    now: Timestamp,
) -> StoreResult<Vec<ExpiredLease>> {
    store
        .write(|tx| async move {
            let result = async {
                let by = Commit::system(SystemActor::Admin, now)?;
                let mut res = tx.run(Stmt::new(HELD)).await?;
                let rows: Vec<Json> = res.take(0)?;
                let mut ended = Vec::new();
                for row in rows {
                    let id = key_of(&row)?;
                    let task = decode_task(&id, row)?.task;
                    let decision = decide_expire_all(&task);
                    ended.extend(expire(&tx, &by, &task, decision).await?);
                }
                Ok(ended)
            }
            .await;
            (tx, result)
        })
        .await
}

// ---------------------------------------------------------------------------------------------
// The decisions, applied
// ---------------------------------------------------------------------------------------------

/// Claims `loaded` for `claimant`, deciding with [`decide_claim`].
async fn claim_one(
    tx: &Tx,
    by: &Commit,
    claimant: &muster_core::AgentId,
    loaded: Loaded,
    lease: Lease,
) -> Result<ClaimGranted, Fail> {
    let old = &loaded.task;
    let facts = loaded.facts(by.now);
    match decide_claim(claimant, &facts, old.last_claim()) {
        ClaimDecision::Refuse(why) => Err(match (why, old.claim()) {
            (NotReady::Claimed { .. }, Some(c)) => StoreError::AlreadyClaimed {
                holder: c.agent.clone(),
            },
            (why, _) => StoreError::NotReady(why),
        }
        .into()),
        ClaimDecision::AlreadyYours => {
            let Some(claim) = old.claim() else {
                return Err(StoreError::NotReady(NotReady::Inconsistent).into());
            };
            // The holder's own claim renews, as `renew` would, and keeps its token.
            let RenewDecision::Extend { until } =
                decide_renewal(&claim.token, old, assess(&facts), by.now, &policy(lease))
            else {
                return Err(StoreError::NotReady(NotReady::Inconsistent).into());
            };
            let extended = Claim {
                lease_until: until,
                ..claim.clone()
            };
            let new = changed(old, |p| p.state = TaskState::InProgress(extended.clone()))?;
            put(tx, old, &new).await?;
            Ok(ClaimGranted {
                task: old.id.clone(),
                token: extended.token,
                epoch: extended.epoch,
                lease_until: until,
                mode: ClaimMode::Fresh,
                repeat: Repeat::AlreadyYours,
            })
        }
        ClaimDecision::Take { mode, last_claim } => {
            let epoch = old
                .claim_epoch()
                .next()
                .ok_or(ClaimFailure::Exhausted("claim epochs"))?;
            let token = fresh_token()?;
            let lease_until = later(by.now, lease.get())?;
            let claim = Claim {
                agent: claimant.clone(),
                token: token.clone(),
                epoch,
                claimed_at: by.now,
                lease_until,
            };
            let new = changed(old, |p| {
                p.state = TaskState::InProgress(claim);
                p.last_claim = last_claim;
                p.claim_epoch = epoch;
            })?;
            put(tx, old, &new).await?;
            let mut place = Place::of(&new);
            if mode == ClaimMode::TakeOverExpired {
                // The old claim ended first, by the claimer's request: its `before` is the
                // task with the old claim, its `after` the task with the new one, since the
                // task goes straight from one holder to the other.
                by.event(
                    tx,
                    &mut place,
                    EventVerb::Expired,
                    Some(state_json(old)),
                    Some(state_json(&new)),
                )
                .await?;
            }
            by.event(
                tx,
                &mut place,
                EventVerb::Claimed,
                Some(json!({"status": old.status()})),
                Some(state_json(&new)),
            )
            .await?;
            Ok(ClaimGranted {
                task: old.id.clone(),
                token,
                epoch,
                lease_until,
                mode,
                repeat: Repeat::New,
            })
        }
    }
}

/// Renews the claim `token` presents on `loaded`, deciding with [`decide_renewal`].
async fn renew_one(
    tx: &Tx,
    by: &Commit,
    loaded: Loaded,
    token: &ClaimToken,
    lease: Lease,
) -> Result<Renewed, Fail> {
    let old = &loaded.task;
    let readiness = assess(&loaded.facts(by.now));
    match decide_renewal(token, old, readiness, by.now, &policy(lease)) {
        RenewDecision::Extend { until } => {
            let Some(claim) = old.claim() else {
                return Err(StoreError::LeaseLost(LeaseLost::UnknownToken).into());
            };
            let extended = Claim {
                lease_until: until,
                ..claim.clone()
            };
            let new = changed(old, |p| p.state = TaskState::InProgress(extended))?;
            // A lease extended writes the task, and no event.
            put(tx, old, &new).await?;
            Ok(Renewed {
                lease_until: until,
                mode: RenewMode::Extended,
            })
        }
        RenewDecision::Revive { until, last_claim } => {
            let Some(last) = old.last_claim() else {
                return Err(StoreError::LeaseLost(LeaseLost::UnknownToken).into());
            };
            let claim = Claim {
                agent: last.agent.clone(),
                token: last.token.clone(),
                epoch: last.epoch,
                claimed_at: by.now,
                lease_until: until,
            };
            let new = changed(old, |p| {
                p.state = TaskState::InProgress(claim);
                p.last_claim = last_claim;
            })?;
            put(tx, old, &new).await?;
            let mut place = Place::of(&new);
            by.event(
                tx,
                &mut place,
                EventVerb::Revived,
                Some(state_json(old)),
                Some(state_json(&new)),
            )
            .await?;
            Ok(Renewed {
                lease_until: until,
                mode: RenewMode::Revived,
            })
        }
        RenewDecision::Lost(why) => Err(StoreError::LeaseLost(why).into()),
    }
}

/// Releases the claim `token` presents on `loaded`, deciding with [`decide_holder_action`],
/// and returns where the commit's next event about the task goes.
async fn release_one(
    tx: &Tx,
    by: &Commit,
    loaded: Loaded,
    token: &ClaimToken,
) -> Result<Place, Fail> {
    let old = &loaded.task;
    let readiness = assess(&loaded.facts(by.now));
    let credential = Credential::Token(token.clone());
    let decision = decide_holder_action(HolderAction::Release, &credential, old, readiness, by.now)
        .map_err(StoreError::from)?;
    let (before, state, last_claim, revived) = match decision {
        HolderDecision::Apply { to, last_claim } => {
            (state_json(old), released(to)?, last_claim, None)
        }
        HolderDecision::Force { to, last_claim, .. } => {
            (state_json(old), released(to)?, Some(last_claim), None)
        }
        HolderDecision::Revive { to, last_claim } => {
            // The expired claim is revived and ended in this commit; its lease isn't known,
            // so the `revived` event names its agent and epoch only.
            let Some(last) = old.last_claim() else {
                return Err(StoreError::LeaseLost(LeaseLost::UnknownToken).into());
            };
            let revived = json!({
                "status": Status::InProgress,
                "claim": {"agent": last.agent, "epoch": last.epoch},
            });
            (revived.clone(), released(to)?, last_claim, Some(revived))
        }
        HolderDecision::ReleaseExpired { last_claim } => {
            (state_json(old), old.state().clone(), Some(last_claim), None)
        }
    };
    let new = changed(old, |p| {
        p.state = state;
        p.last_claim = last_claim;
    })?;
    put(tx, old, &new).await?;
    let mut place = Place::of(&new);
    if let Some(revived) = revived {
        by.event(
            tx,
            &mut place,
            EventVerb::Revived,
            Some(state_json(old)),
            Some(revived),
        )
        .await?;
    }
    by.event(
        tx,
        &mut place,
        EventVerb::Released,
        Some(before),
        Some(state_json(&new)),
    )
    .await?;
    Ok(place)
}

/// The state a release leaves, once its decision says the task moves to `to`: `open`.
fn released(to: Status) -> Result<TaskState, Fail> {
    match to {
        Status::Open => Ok(TaskState::Open),
        _ => Err(StoreError::Invariant(muster_core::InvariantViolation::StatusAndClaim).into()),
    }
}

/// Applies an expiry decision ([`decide_expiry`], [`decide_expire_all`]) to `old`: the task
/// goes back to `open` with the `last_claim` the decision carries, its epoch unchanged, and an
/// `expired` event names the holder. [`ExpiryDecision::Keep`] writes nothing.
async fn expire(
    tx: &Tx,
    by: &Commit,
    old: &Task,
    decision: ExpiryDecision,
) -> Result<Option<ExpiredLease>, Fail> {
    let ExpiryDecision::Expire {
        to,
        holder,
        last_claim,
    } = decision
    else {
        return Ok(None);
    };
    let state = released(to)?;
    let new = changed(old, |p| {
        p.state = state;
        p.last_claim = Some(last_claim);
    })?;
    put(tx, old, &new).await?;
    let mut place = Place::of(&new);
    by.event(
        tx,
        &mut place,
        EventVerb::Expired,
        Some(state_json(old)),
        Some(state_json(&new)),
    )
    .await?;
    Ok(Some(ExpiredLease {
        task: old.id.clone(),
        holder,
    }))
}

/// Attaches `note` by `author` to the task `place` is about, with its `note_added` event, in
/// the commit that wrote the task.
async fn add_note(
    tx: &Tx,
    by: &Commit,
    place: &mut Place,
    author: &muster_core::AgentId,
    note: &NewNote,
) -> Result<(), Fail> {
    tx.run(
        Stmt::new(NOTE)
            .bind(TASK, task_record(&place.task))
            .bind(AUTHOR, author.to_string())
            .bind(KIND, wire(&note.kind)?)
            .bind(BODY, note.body.clone())
            .bind(AT, by.at),
    )
    .await?;
    by.event(
        tx,
        place,
        EventVerb::NoteAdded,
        None,
        Some(json!({"kind": note.kind, "author": author})),
    )
    .await
}

// ---------------------------------------------------------------------------------------------
// Reading the task and its facts
// ---------------------------------------------------------------------------------------------

/// A task as stored, with the facts readiness needs, read in one snapshot.
struct Loaded {
    task: Task,
    blocker_statuses: Vec<Status>,
    parent_defer_until: Option<Timestamp>,
}

impl Loaded {
    /// The facts [`assess`] and [`decide_claim`] judge, at `now`.
    fn facts(&self, now: Timestamp) -> ReadinessFacts<'_> {
        ReadinessFacts {
            status: self.task.status(),
            kind: self.task.kind,
            claim: self.task.claim(),
            blocker_statuses: &self.blocker_statuses,
            defer_until: self.task.defer_until,
            parent_defer_until: self.parent_defer_until,
            now,
        }
    }
}

/// Reads `id` and its facts in the write's transaction; [`Missing::Task`] if it doesn't exist.
async fn load(tx: &Tx, id: &TaskId) -> Result<Loaded, Fail> {
    let mut res = tx.run(Stmt::new(LOAD).bind(TASK, task_record(id))).await?;
    let row: Option<Json> = res.take(0)?;
    let row = row.ok_or_else(|| Fail::Store(StoreError::NotFound(Missing::Task(id.clone()))))?;
    decode_task(id, row)
}

/// The first task of `query` that [`assess`] calls ready at `now`, read a page at a time in
/// `ready`'s order inside the write's transaction. An unknown project is [`Missing::Project`],
/// and nothing ready is [`Missing::ReadyTask`]. A candidate whose record isn't a task is
/// reported and passed over, as `ready` passes it over, so one bad record can't stop every
/// claim.
async fn first_ready(tx: &Tx, query: &ReadyQuery, now: Timestamp) -> Result<Loaded, Fail> {
    let labels: Vec<String> = query.labels.iter().cloned().collect();
    if let Some(project) = &query.project {
        let mut res = tx
            .run(Stmt::new(PROJECT_EXISTS).bind(PROJECT, project_record(project)))
            .await?;
        let found: Option<RecordId> = res.take(0)?;
        if found.is_none() {
            return Err(StoreError::NotFound(Missing::Project(project.clone())).into());
        }
    }
    let mut start = 0_i64;
    loop {
        let stmt = match &query.project {
            Some(project) => {
                Stmt::new(CANDIDATES_IN_PROJECT).bind(PROJECT, project_record(project))
            }
            None => Stmt::new(CANDIDATES_EVERYWHERE),
        }
        .bind(LABELS, labels.clone())
        .bind(PAGE, CANDIDATE_PAGE)
        .bind(START, start);
        let mut res = tx.run(stmt).await?;
        let rows: Vec<Json> = res.take(0)?;
        let full = i64::try_from(rows.len()).is_ok_and(|n| n >= CANDIDATE_PAGE);
        for row in rows {
            let id = key_of(&row)?;
            let loaded = match decode_task(&id, row) {
                Ok(loaded) => loaded,
                Err(Fail::Store(StoreError::Unavailable(e))) => {
                    tracing::error!(task = %id, error = %e, "a task record isn't a task; not claimable");
                    continue;
                }
                Err(e) => return Err(e),
            };
            if matches!(assess(&loaded.facts(now)), Readiness::Ready(_)) {
                return Ok(loaded);
            }
        }
        if !full {
            return Err(StoreError::NotFound(Missing::ReadyTask).into());
        }
        start += CANDIDATE_PAGE;
    }
}

/// A row's task id, from its `key` (`['uwb', 17]`).
fn key_of(row: &Json) -> Result<TaskId, Fail> {
    let key = row.get("key").ok_or(ClaimFailure::Key)?;
    let (project, number): (String, u32) =
        serde_json::from_value(key.clone()).map_err(|_| ClaimFailure::Key)?;
    Ok(TaskId {
        project: ProjectKey::new(project).map_err(|_| ClaimFailure::Key)?,
        number: TaskNumber::new(core::num::NonZeroU32::new(number).ok_or(ClaimFailure::Key)?),
    })
}

/// A row of [`LOAD`], the candidates' queries or [`HELD`] as a task and its facts. The record's
/// fields are the flat JSON [`Task`] reads, apart from its id, which is written `uwb-17`, its
/// `project`, which the id holds, and the extra fields beside them.
fn decode_task(id: &TaskId, row: Json) -> Result<Loaded, Fail> {
    let unreadable = |source| {
        Fail::from(ClaimFailure::Unreadable {
            id: id.clone(),
            source,
        })
    };
    let Json::Object(mut fields) = row else {
        return Err(unreadable(None));
    };
    for gone in ["id", "project", "key"] {
        fields.remove(gone);
    }
    let blocker_statuses: Vec<Status> = match fields.remove("blocker_statuses") {
        Some(v) => serde_json::from_value(v).map_err(|e| unreadable(Some(e)))?,
        None => Vec::new(),
    };
    let parent_defer: Vec<Option<Timestamp>> = match fields.remove("parent_defer") {
        Some(v) => serde_json::from_value(v).map_err(|e| unreadable(Some(e)))?,
        None => Vec::new(),
    };
    fields.insert("id".into(), Json::String(id.to_string()));
    let task: Task =
        serde_json::from_value(Json::Object(fields)).map_err(|e| unreadable(Some(e)))?;
    Ok(Loaded {
        task,
        blocker_statuses,
        parent_defer_until: parent_defer.into_iter().flatten().next(),
    })
}

// ---------------------------------------------------------------------------------------------
// Writing the task
// ---------------------------------------------------------------------------------------------

/// `old` changed by `change`, at its next revision, checked by [`Task::new`], so a decision
/// applied wrongly is refused before anything is written.
fn changed(old: &Task, change: impl FnOnce(&mut muster_core::TaskParts)) -> Result<Task, Fail> {
    let mut parts = old.clone().into_parts();
    change(&mut parts);
    parts.rev = parts
        .rev
        .next()
        .ok_or(ClaimFailure::Exhausted("revisions"))?;
    Ok(Task::new(parts)?)
}

/// Writes the claim fields of `new` over `old`: the status and claim, `last_claim`,
/// `claim_epoch` and the bumped `rev`. `updated_at` is the schema's `VALUE time::now()`.
async fn put(tx: &Tx, old: &Task, new: &Task) -> Result<(), Fail> {
    let stmt = match (new.claim(), old.claim(), new.status()) {
        (Some(c), _, _) => Stmt::new(HOLD)
            .bind(AGENT, c.agent.to_string())
            .bind(CLAIM_TOKEN, c.token.expose().to_owned())
            .bind(EPOCH, c.epoch.get())
            .bind(CLAIMED_AT, to_datetime(c.claimed_at)?)
            .bind(LEASE_UNTIL, to_datetime(c.lease_until)?),
        (None, Some(_), Status::Open) => Stmt::new(FREE),
        (None, None, _) if new.status() == old.status() => Stmt::new(MARK),
        _ => {
            return Err(
                StoreError::Invariant(muster_core::InvariantViolation::StatusAndClaim).into(),
            );
        }
    };
    tx.run(
        stmt.bind(TASK, task_record(&new.id))
            .bind(LAST_CLAIM, last_claim_value(new.last_claim())?)
            .bind(CLAIM_EPOCH, new.claim_epoch().get())
            .bind(REV, new.rev.get()),
    )
    .await?;
    Ok(())
}

/// `last_claim` as the schema's object, or `NONE` when there is none, so the field is absent.
fn last_claim_value(last: Option<&LastClaim>) -> Result<Value, Fail> {
    let Some(last) = last else {
        return Ok(Value::None);
    };
    let mut o = Object::new();
    o.insert("agent", last.agent.to_string());
    o.insert("token", last.token.expose().to_owned());
    o.insert("epoch", last.epoch.get());
    o.insert("ended", wire(&last.ended)?);
    Ok(Value::Object(o))
}

/// A new claim token: 32 bytes from the operating system's CSPRNG, as 64 lowercase hex digits.
fn fresh_token() -> Result<ClaimToken, Fail> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(ClaimFailure::Randomness)?;
    let hex: String = bytes
        .iter()
        .flat_map(|b| [HEX[usize::from(b >> 4)], HEX[usize::from(b & 0x0f)]])
        .map(char::from)
        .collect();
    Ok(ClaimToken::from_hex(hex).map_err(|_| ClaimFailure::Token)?)
}

// ---------------------------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------------------------

/// Who a commit's events name, and when.
struct Commit {
    actor: String,
    machine: String,
    now: Timestamp,
    at: Datetime,
}

impl Commit {
    /// The requesting agent's commit, at the request's `now`.
    fn agent(ctx: &WriteContext) -> Result<Self, Fail> {
        Ok(Self {
            actor: ctx.agent.to_string(),
            machine: ctx.agent.machine().to_string(),
            now: ctx.now,
            at: to_datetime(ctx.now)?,
        })
    }

    /// A commit `musterd` makes itself, as `actor`, on the machine [`SERVER_MACHINE`].
    fn system(actor: SystemActor, now: Timestamp) -> Result<Self, Fail> {
        let Json::String(actor) = wire(&actor)? else {
            return Err(ClaimFailure::Actor.into());
        };
        Ok(Self {
            actor,
            machine: SERVER_MACHINE.to_owned(),
            now,
            at: to_datetime(now)?,
        })
    }

    /// Records an event about the task `place` is about, at its next place in the commit.
    async fn event(
        &self,
        tx: &Tx,
        place: &mut Place,
        verb: EventVerb,
        before: Option<Json>,
        after: Option<Json>,
    ) -> Result<(), Fail> {
        let seq = place.seq;
        place.seq = seq
            .checked_add(1)
            .ok_or(ClaimFailure::Exhausted("event places"))?;
        let whole = |v: Option<Json>| v.map_or(Value::None, SurrealValue::into_value);
        tx.run(
            Stmt::new(EVENT)
                .bind(TASK, task_record(&place.task))
                .bind(TASK_REV, place.rev)
                .bind(TASK_SEQ, seq)
                .bind(ACTOR, self.actor.clone())
                .bind(MACHINE, self.machine.clone())
                .bind(VERB, wire(&verb)?)
                .bind(BEFORE_FIELDS, whole(before))
                .bind(AFTER_FIELDS, whole(after))
                .bind(AT, self.at),
        )
        .await?;
        Ok(())
    }
}

/// Where a commit's next event about a task goes: the task's `rev` after the commit, and the
/// next `task_seq`.
struct Place {
    task: TaskId,
    rev: u32,
    seq: u16,
}

impl Place {
    /// The first place in the commit that wrote `task`.
    fn of(task: &Task) -> Self {
        Self {
            task: task.id.clone(),
            rev: task.rev.get(),
            seq: 0,
        }
    }
}

/// A task's status and what the status carries, for an event: a claim by its agent, epoch
/// and lease end, never its token.
fn state_json(task: &Task) -> Json {
    let mut m = Map::new();
    m.insert("status".into(), json!(task.status()));
    if let Some(c) = task.claim() {
        m.insert(
            "claim".into(),
            json!({"agent": c.agent, "epoch": c.epoch, "lease_until": c.lease_until}),
        );
    }
    if let Some(b) = task.state().blocked() {
        m.insert(
            "blocked".into(),
            json!({"reason": b.reason, "on": b.on, "since": b.since}),
        );
    }
    if let Some(c) = task.state().closure() {
        m.insert("outcome".into(), json!(c.outcome));
        if let Some(report) = &c.report {
            m.insert("report".into(), json!(report));
        }
    }
    Json::Object(m)
}

// ---------------------------------------------------------------------------------------------
// Small pieces
// ---------------------------------------------------------------------------------------------

/// The policy a request's own lease makes: the lease asked for, the rest as configured by
/// default. The renewal decisions read only its `lease`.
fn policy(lease: Lease) -> LeasePolicy {
    LeasePolicy {
        lease: lease.get(),
        ..LeasePolicy::default()
    }
}

/// `now` plus a lease.
fn later(now: Timestamp, lease: SignedDuration) -> Result<Timestamp, Fail> {
    now.checked_add(lease)
        .map_err(|_| ClaimFailure::Exhausted("time").into())
}

/// `task:[project, number]`, the number an `int`.
fn task_record(id: &TaskId) -> RecordId {
    let key: Array = vec![
        Value::String(id.project.as_str().to_owned()),
        i64::from(id.number.get()).into_value(),
    ]
    .into();
    RecordId::new("task", key)
}

/// `project:<key>`.
fn project_record(key: &ProjectKey) -> RecordId {
    RecordId::new("project", key.as_str().to_owned())
}

/// A closed-set value (a verb, a kind, how a claim ended) in its wire spelling, the one the
/// schema's literal types hold.
fn wire<T: serde::Serialize>(value: &T) -> Result<Json, Fail> {
    serde_json::to_value(value).map_err(|e| ClaimFailure::Encode(e).into())
}

/// What can't happen unless the database or a type disagrees with the schema: the source of
/// a [`StoreError::Unavailable`], never a refusal of the request. None carries a token.
#[derive(Debug, thiserror::Error)]
enum ClaimFailure {
    /// A counter ran past its type: claim epochs, revisions, event places, or time.
    #[error("{0} ran out")]
    Exhausted(&'static str),
    /// The operating system had no randomness for a claim token.
    #[error("the operating system has no randomness for a claim token")]
    Randomness(#[source] getrandom::Error),
    /// A new token wasn't 64 hex digits: a bug.
    #[error("a new claim token isn't 64 hex digits")]
    Token,
    /// A row's key isn't a task's.
    #[error("a record key that isn't a task's")]
    Key,
    /// A system actor with no wire name.
    #[error("a system actor with no name")]
    Actor,
    /// A value that doesn't serialize.
    #[error("a value didn't encode")]
    Encode(#[source] serde_json::Error),
    /// A task record `muster-core` refuses: a bug, reported loudly.
    #[error("task {id} holds a record that isn't a task")]
    Unreadable {
        /// The task.
        id: TaskId,
        /// Why it was refused; none when the record wasn't an object.
        #[source]
        source: Option<serde_json::Error>,
    },
}

impl From<ClaimFailure> for Fail {
    fn from(e: ClaimFailure) -> Self {
        Self::Store(StoreError::Unavailable(Box::new(e)))
    }
}
