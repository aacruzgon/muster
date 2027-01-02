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
//! - **Runs** (docs/procedures.md). Whoever comes to hold a task at its run's `work` step, by a
//!   claim or by reviving one, is written into the run's authors with the claim
//!   ([`with_author`]). A claim of a task that serves a run bumps the served task's `rev`, so
//!   it conflicts with a report that makes the claimer an author or voids the round.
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
    HolderAction, HolderDecision, Lease, LeaseLost, LeasePolicy, NotReady, ProjectKey, Readiness,
    RenewDecision, RenewMode, Repeat, Status, SystemActor, Task, TaskId, TaskNumber, TaskState,
    assess, decide_claim, decide_expire_all, decide_expiry, decide_holder_action, decide_renewal,
    granted_lease, is_stale_claim,
};
use serde::Deserialize;
use serde_json::{Value as Json, json};
use surrealdb::types::RecordId;

use crate::commit::{
    Commit, Loaded, Place, changed, decode_loaded, last_claim_value, load, load_decoded,
    state_json, task_record, write_task,
};
use crate::read::{BadTask, LiveCursor, live_ranges};
use crate::run::{bump_served, void_rounds, with_author};
use crate::surreal::{Fail, Param, Stmt, SurrealStore, Tx, to_datetime};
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
const LEASE: Param = Param::new("lease");
const LAST_CLAIM: Param = Param::new("last_claim");
const CLAIM_EPOCH: Param = Param::new("claim_epoch");
const REV: Param = Param::new("rev");

/// The candidates of a claim of the next ready task, a page at a time, in `ready`'s order:
/// what [`assess`] could call ready (statuses `open` and `in_progress`, no epics, every label),
/// each with its facts and its key.
/// Grouped equality pairs let SurrealDB 4.0.1 seek both columns of `task_status`
/// (docs/spikes/gate-1-latency.md#where-readys-time-goes-now).
/// A candidate comes without its large fields (`OMIT`), as `ready`'s do, and only the task
/// claimed is read whole: a page of 50 candidates with 1 MiB bodies was a 50 MiB reply, near the
/// SDK's 64 MiB limit on one message, past which the SDK resets the connection every request
/// shares (GitHub #459).
pub(super) const CANDIDATES_IN_PROJECT: &str = concat!(
    "SELECT *, ",
    crate::procedure::procedure_fields!(),
    "record::id(id) AS key, \
    <-blocks<-task.status AS blocker_statuses, <-parent_of<-task.defer_until AS parent_defer \
    OMIT ",
    crate::procedure::large_fields!(),
    " FROM task WHERE ((project = $project AND status = 'open') OR (project = $project AND status = 'in_progress')) \
    AND kind != 'epic' AND labels CONTAINSALL $labels \
    ORDER BY priority, created_at, id LIMIT $page START $start"
);
/// Across every project, a page is read from a cursor, as `ready` reads it ([`live_ranges`],
/// beside which `read.rs` says how), so it costs the same however far in it is (GitHub #353).
/// The graph fields are the outer `SELECT`'s, which 4.0.1 projects above its `LIMIT`, so they
/// are read for the page's rows only (GitHub #345).
pub(super) const CANDIDATES_EVERYWHERE: &str = concat!(
    "SELECT *, ",
    crate::procedure::procedure_fields!(),
    "id<-blocks<-task.status AS blocker_statuses, \
     id<-parent_of<-task.defer_until AS parent_defer FROM ",
    live_ranges!(
        concat!(
            "*, record::id(id) AS key OMIT ",
            crate::procedure::large_fields!()
        ),
        ""
    ),
    " ORDER BY priority, created_at, id LIMIT $page"
);

/// How many candidates one page of a claim of the next ready task reads.
const CANDIDATE_PAGE: i64 = 50;

/// The tasks whose lease ran out by `$now`: the reaper's pass, before it decides each again in
/// a transaction of its own. A lease ends at, not after, `lease_until`.
pub(super) const DUE: &str = "SELECT record::id(id) AS key FROM task \
    WHERE status = 'in_progress' AND claim.lease_until <= $now ORDER BY id";

/// The keys of every task that holds a claim, for expire-all, which reads each whole in turn:
/// read whole together, a hundred held tasks with 1 MiB bodies were a reply past the SDK's
/// 64 MiB limit on one message (GitHub #459).
pub(super) const HELD: &str = "SELECT record::id(id) AS key FROM task \
    WHERE status = 'in_progress' ORDER BY id";

const PROJECT_EXISTS: &str = "SELECT VALUE id FROM ONLY $project";

/// The task holds this claim: `in_progress`, the claim written field by field so its token
/// binds as `$claim_token`.
const HOLD: &str = "UPDATE ONLY $task SET status = 'in_progress', claim = { agent: $agent, \
    token: $claim_token, epoch: $epoch, claimed_at: $claimed_at, lease_until: $lease_until, lease: $lease }, \
    last_claim = $last_claim, claim_epoch = $claim_epoch, rev = $rev RETURN NONE";
/// The task's claim ended: `open`, with no claim.
const FREE: &str = "UPDATE ONLY $task SET status = 'open', claim = NONE, \
    last_claim = $last_claim, claim_epoch = $claim_epoch, rev = $rev RETURN NONE";
/// Only `last_claim` changed: the holder released a claim the reaper had already ended.
const MARK: &str = "UPDATE ONLY $task SET last_claim = $last_claim, claim_epoch = $claim_epoch, \
    rev = $rev RETURN NONE";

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
                    let loaded = first_ready(&tx, query, ctx).await?;
                    claim_one(&tx, &by, &ctx.agent, loaded, request.lease).await
                }
            }
        }
        .await;
        (tx, result)
    };
    // A claim of the next ready task moves on to the next candidate on each conflict, and
    // tries up to 5 (docs/concurrency.md, step 4); a claim by id has the one retry policy.
    let claimed = match request.target {
        ClaimTarget::Task(_) => store.write_once(ctx, respond, body).await?,
        ClaimTarget::NextReady(_) => store.write_once_next_ready(ctx, respond, body).await?,
    };
    if let Written::Fresh(claim) = &claimed {
        if claim.mode == ClaimMode::TakeOverExpired {
            crate::telemetry::event(crate::telemetry::StoreEvent::Expired(1));
        }
        if claim.repeat == Repeat::AlreadyYours {
            crate::telemetry::event(crate::telemetry::StoreEvent::Renewal(
                muster_core::RenewMode::Extended,
            ));
        }
    }
    Ok(claimed)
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
                    by.note(&tx, &mut place, &ctx.agent, note.kind, &note.body, None)
                        .await?;
                }
                Ok(load(&tx, task).await?.task)
            }
            .await;
            (tx, result)
        })
        .await
}

/// The length of a claim's lease, if it is recorded, when its holder was last seen, and whether
/// that is retired; neither of these for an agent that isn't recorded.
#[derive(Deserialize)]
struct HolderRow {
    lease: Option<Lease>,
    last_seen: Option<Timestamp>,
    retired_at: Option<Timestamp>,
}

/// The claims that [`is_stale_claim`] calls stale at `now`, in key order, each by its own lease,
/// or by `default_lease` if it was made before lengths were recorded. Joins the active claims to
/// their holders by the agent record's compound key.
pub(crate) async fn stale_claims(
    store: &SurrealStore,
    now: Timestamp,
    default_lease: SignedDuration,
) -> StoreResult<Vec<TaskId>> {
    const HOLDERS: &str = "SELECT key, lease, holder.last_seen AS last_seen, \
        holder.retired_at AS retired_at FROM (SELECT record::id(id) AS key, \
        claim.lease AS lease, \
        type::record('agent', string::split(claim.agent, ':')) AS holder \
        FROM task WHERE status = 'in_progress') ORDER BY key";
    store
        .read(|tx| async move {
            let result = async {
                let mut res = tx.run(Stmt::new(HOLDERS)).await?;
                let rows: Vec<Json> = res.take(0)?;
                let mut stale = Vec::new();
                for row in rows {
                    let id = key_of(&row)?;
                    let holder: HolderRow =
                        serde_json::from_value(row).map_err(ClaimFailure::Holder)?;
                    let lease = holder.lease.map_or(default_lease, Lease::get);
                    let retired = holder.retired_at.is_some();
                    if is_stale_claim(lease, holder.last_seen, retired, now) {
                        stale.push(id);
                    }
                }
                Ok(stale)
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
                    let decision = muster_core::expiry_for_round(
                        decide_expiry(&loaded.task, now),
                        loaded.facts(now).spawn_round,
                    );
                    expire(&tx, &by, &loaded.task, decision).await
                }
                .await;
                (tx, result)
            })
            .await;
        match one {
            Ok(found) => {
                crate::telemetry::event(crate::telemetry::StoreEvent::Expired(u64::from(
                    found.is_some(),
                )));
                ended.extend(found);
            }
            Err(StoreError::Busy) => {
                tracing::warn!(task = %id, "the reaper's expiry stayed busy; left for the next pass");
            }
            Err(e) => return Err(e),
        }
    }
    Ok(ended)
}

/// [`crate::Store::expire_all`], `musterd admin expire-all`: every task that holds a claim,
/// decided by [`decide_expire_all`], each in a transaction of its own.
///
/// One transaction per task, as the reaper's: one for all of them was one commit, one change
/// set of `task`'s feed with every held task whole, which past the SDK's 64 MiB limit on a
/// reply no reader of the feed could read (GitHub #459).
///
/// Each claim it ends goes into `ended` as its transaction commits, so a failure part way
/// leaves the caller those ended before it.
pub(crate) async fn expire_all(
    store: &SurrealStore,
    now: Timestamp,
    ended: &mut Vec<ExpiredLease>,
) -> StoreResult<()> {
    let held: Vec<TaskId> = store
        .read(|tx| async move {
            let result = async {
                let mut res = tx.run(Stmt::new(HELD)).await?;
                let rows: Vec<Json> = res.take(0)?;
                rows.into_iter().map(|row| key_of(&row)).collect()
            }
            .await;
            (tx, result)
        })
        .await?;
    for id in &held {
        let one = store
            .write(|tx| async move {
                let result = async {
                    let by = Commit::system(SystemActor::Admin, now)?;
                    let loaded = load(&tx, id).await?;
                    let decision = muster_core::expiry_for_round(
                        decide_expire_all(&loaded.task),
                        loaded.facts(now).spawn_round,
                    );
                    expire(&tx, &by, &loaded.task, decision).await
                }
                .await;
                (tx, result)
            })
            .await?;
        ended.extend(one);
    }
    Ok(())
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
            let granted = granted_lease(Some(claim), by.now, until, lease);
            let extended = Claim {
                lease_until: until,
                lease: Some(granted),
                ..claim.clone()
            };
            let new = changed(old, |p| p.state = TaskState::InProgress(extended.clone()))?;
            put(tx, old, &new).await?;
            Ok(ClaimGranted {
                task: old.id.clone(),
                token: extended.token,
                epoch: extended.epoch,
                lease_until: until,
                lease: granted,
                mode: ClaimMode::Fresh,
                repeat: Repeat::AlreadyYours,
            })
        }
        ClaimDecision::Take { mode, last_claim } => {
            let run = with_author(&loaded, claimant, by.now).map_err(StoreError::from)?;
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
                lease: Some(lease),
            };
            let new = changed(old, |p| {
                p.state = TaskState::InProgress(claim);
                p.last_claim = last_claim;
                p.claim_epoch = epoch;
                p.procedure = run.or(p.procedure.take());
            })?;
            put(tx, old, &new).await?;
            bump_served(tx, old).await?;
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
                lease,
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
            let granted = granted_lease(Some(claim), by.now, until, lease);
            let extended = Claim {
                lease_until: until,
                lease: Some(granted),
                ..claim.clone()
            };
            let new = changed(old, |p| p.state = TaskState::InProgress(extended))?;
            // A lease extended writes the task, and no event.
            put(tx, old, &new).await?;
            Ok(Renewed {
                lease_until: until,
                lease: granted,
                mode: RenewMode::Extended,
            })
        }
        RenewDecision::Revive { until, last_claim } => {
            let Some(last) = old.last_claim() else {
                return Err(StoreError::LeaseLost(LeaseLost::UnknownToken).into());
            };
            let run = with_author(&loaded, &last.agent, by.now).map_err(StoreError::from)?;
            let claim = Claim {
                agent: last.agent.clone(),
                token: last.token.clone(),
                epoch: last.epoch,
                claimed_at: by.now,
                lease_until: until,
                lease: Some(lease),
            };
            let new = changed(old, |p| {
                p.state = TaskState::InProgress(claim);
                p.last_claim = last_claim;
                p.procedure = run.or(p.procedure.take());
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
                lease,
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
            // `decide_holder_action` never answers this for a release: of an expired claim it
            // answers `ReleaseExpired`, below, which revives nothing. Were it to, the expired
            // claim would be revived and ended in this commit; its lease isn't known, so the
            // `revived` event names its agent and epoch only.
            let Some(last) = old.last_claim() else {
                return Err(StoreError::LeaseLost(LeaseLost::UnknownToken).into());
            };
            let revived = json!({
                "status": Status::InProgress,
                "claim": {"agent": last.agent, "epoch": last.epoch},
            });
            (revived.clone(), released(to)?, last_claim, Some(revived))
        }
        HolderDecision::Supersede { last_claim } => {
            let (place, awaited) = crate::lifecycle::supersede(tx, by, old, last_claim).await?;
            void_rounds(tx, by, awaited, None).await?;
            return Ok(place);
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
    let (to, holder, last_claim) = match decision {
        ExpiryDecision::Keep => return Ok(None),
        ExpiryDecision::Supersede { holder, last_claim } => {
            let last_claim = Some(last_claim);
            let (_, awaited) = crate::lifecycle::supersede(tx, by, old, last_claim).await?;
            void_rounds(tx, by, awaited, None).await?;
            return Ok(Some(ExpiredLease {
                task: old.id.clone(),
                holder,
            }));
        }
        ExpiryDecision::Expire {
            to,
            holder,
            last_claim,
        } => (to, holder, last_claim),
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

// ---------------------------------------------------------------------------------------------
// Reading the task and its facts
// ---------------------------------------------------------------------------------------------

/// The first task of `query` that [`assess`] calls ready at `now`, read a page at a time in
/// `ready`'s order inside the write's transaction. An unknown project is [`Missing::Project`],
/// and nothing ready is [`Missing::ReadyTask`]. A candidate whose record doesn't decode or
/// breaks an invariant is logged and passed over, as `ready` passes it over, so one bad record
/// can't stop every claim. One the claimer may not take is passed over too: a spawned task that
/// excludes it as an author, and a task at a `work` step whose run has 64 other authors.
async fn first_ready(tx: &Tx, query: &ReadyQuery, ctx: &WriteContext) -> Result<Loaded, Fail> {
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
    let mut after = LiveCursor::start()?;
    loop {
        let stmt = match &query.project {
            Some(project) => Stmt::new(CANDIDATES_IN_PROJECT)
                .bind(PROJECT, project_record(project))
                .bind(START, start),
            None => after.bind(Stmt::new(CANDIDATES_EVERYWHERE)),
        }
        .bind(LABELS, labels.clone())
        .bind(PAGE, CANDIDATE_PAGE);
        let mut res = tx.run(stmt).await?;
        let rows: Vec<Json> = res.take(0)?;
        let full = i64::try_from(rows.len()).is_ok_and(|n| n >= CANDIDATE_PAGE);
        if query.project.is_none() && full {
            after = LiveCursor::after_page(&rows)?;
        }
        for row in rows {
            let key = row["key"].to_string();
            let Some(loaded) = claimable(&key, judged(row)) else {
                continue;
            };
            let facts = loaded.facts(ctx.now);
            if matches!(assess(&facts), Readiness::Ready(_))
                && !matches!(
                    decide_claim(&ctx.agent, &facts, loaded.task.last_claim()),
                    ClaimDecision::Refuse(_)
                )
                && with_author(&loaded, &ctx.agent, ctx.now).is_ok()
            {
                // The same snapshot, read whole: what the claim writes and hands out. A record
                // that breaks an invariant only in a field the candidates leave out (a report
                // on an open task) is passed over here, as it was when they were read whole.
                if let Some(whole) = claimable(&key, load_decoded(tx, &loaded.task.id).await?) {
                    return Ok(whole);
                }
            }
        }
        if !full {
            return Err(StoreError::NotFound(Missing::ReadyTask).into());
        }
        start += CANDIDATE_PAGE;
    }
}

/// A candidate as `decoded`, or `None`, logged, when its record doesn't decode or breaks an
/// invariant: such a task is never claimable, and passing it over keeps one bad record from
/// stopping every claim.
fn claimable(key: &str, decoded: Result<Loaded, BadTask>) -> Option<Loaded> {
    match decoded {
        Ok(loaded) => Some(loaded),
        Err(BadTask::Invariant(violation)) => {
            tracing::error!(%key, %violation, "a task record breaks an invariant; not claimable");
            None
        }
        Err(BadTask::Decode(bad)) => {
            let error: &dyn core::error::Error = &bad;
            tracing::error!(%key, error, "a task record doesn't decode; not claimable");
            None
        }
    }
}

/// A candidate's row, which comes without its large fields, as a task to judge.
fn judged(mut row: Json) -> Result<Loaded, BadTask> {
    if let Json::Object(fields) = &mut row {
        crate::procedure::without_large_fields(fields);
    }
    decode_loaded(row)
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

// ---------------------------------------------------------------------------------------------
// Writing the task
// ---------------------------------------------------------------------------------------------

/// Writes the claim fields of `new` over `old`: the status and claim, `last_claim`,
/// `claim_epoch` and the bumped `rev`, and its run if the claim changed that. `updated_at` is the schema's `VALUE time::now()`.
async fn put(tx: &Tx, old: &Task, new: &Task) -> Result<(), Fail> {
    if new.procedure != old.procedure {
        return write_task(tx, new).await;
    }
    let stmt = match (new.claim(), old.claim(), new.status()) {
        (Some(c), _, _) => Stmt::new(HOLD)
            .bind(AGENT, c.agent.to_string())
            .bind(CLAIM_TOKEN, c.token.expose().to_owned())
            .bind(EPOCH, c.epoch.get())
            .bind(CLAIMED_AT, to_datetime(c.claimed_at)?)
            .bind(LEASE_UNTIL, to_datetime(c.lease_until)?)
            .bind(LEASE, c.lease.map(String::from)),
        (None, Some(_), Status::Open) => Stmt::new(FREE),
        (None, None, _) if new.status() == old.status() => Stmt::new(MARK),
        _ => {
            return Err(
                StoreError::Invariant(muster_core::InvariantViolation::StatusAndClaim).into(),
            );
        }
    };
    // A lease extended writes the task and no event, so the mark is here too.
    tx.wrote_feed();
    tx.run(
        stmt.bind(TASK, task_record(&new.id))
            .bind(LAST_CLAIM, last_claim_value(new.last_claim())?)
            .bind(CLAIM_EPOCH, new.claim_epoch().get())
            .bind(REV, new.rev.get()),
    )
    .await?;
    Ok(())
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

/// `project:<key>`.
fn project_record(key: &ProjectKey) -> RecordId {
    RecordId::new("project", key.as_str().to_owned())
}

/// What can't happen unless the database or a type disagrees with the schema: the source of
/// a [`StoreError::Unavailable`], never a refusal of the request. None carries a token.
#[derive(Debug, thiserror::Error)]
enum ClaimFailure {
    /// A counter ran past its type: claim epochs, or time.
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
    /// A claim's holder doesn't read as an agent's record.
    #[error("a claim's holder that doesn't decode")]
    Holder(#[source] serde_json::Error),
}

impl From<ClaimFailure> for Fail {
    fn from(e: ClaimFailure) -> Self {
        Self::Store(StoreError::Unavailable(Box::new(e)))
    }
}
