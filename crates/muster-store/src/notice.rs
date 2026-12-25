//! The notices' store methods: the inbox, the read position and the push target
//! (docs/notices.md), over the `notice` table of `0004_notices.surql` (R4).
//!
//! A notice is `notice:[agent, number]`, so one agent's inbox is one key range, read in number
//! order (`notice:[$agent, $after_number]>..[$agent, ..]`, `ORDER BY id`). The numbers come from
//! `counter:notices`, the next number to give ([`notice_counter`] reads it), which only
//! [`write_notices`] and [`raise_notice_counter`] write: both are the notifier's, so they never conflict with a
//! request. [`write_notices`] writes a notice once: it looks for the repeat first, so the
//! `notice_once` index is the guard of a bug, never the path of a repeat. The index doesn't
//! hold between rows that name no task (`health`), where the look is all there is.

use std::collections::BTreeSet;

use jiff::Timestamp;
use muster_core::{
    AgentId, EventId, HealthChange, HealthLevel, NewNotice, Notice, NoticeDetail, NoticeKind,
    NoticeNumber, PushTarget, TaskId, TaskNumber,
};
use serde::{Deserialize, Serialize};
use surrealdb::types::{Array, Datetime, RecordId, SurrealValue, Value};

use crate::commit::task_record;
use crate::request::CountOverflow;
use crate::surreal::{Fail, Param, Stmt, SurrealStore, Tx, to_datetime};
use crate::{
    Inbox, InboxQuery, Owing, PendingPush, PushBacklog, PushSettled, Respond, StoreError,
    StoreResult, UNREAD_COUNTED, UnreadInbox, WriteContext, Written,
};

const ID: Param = Param::new("id");
const AGENT: Param = Param::new("agent");
const AFTER: Param = Param::new("after_number");
const LIMIT: Param = Param::new("limit");
const NEXT: Param = Param::new("next");
const THROUGH: Param = Param::new("through");
const PUSH: Param = Param::new("push");
const BEFORE_TIME: Param = Param::new("before_time");
const IDS: Param = Param::new("ids");
const AT: Param = Param::new("at");
const SINCE: Param = Param::new("since");
const WANTED: Param = Param::new("wanted");
const ROWS: Param = Param::new("rows");

const NEXT_NUMBER: &str = "SELECT VALUE n FROM ONLY counter:notices";
/// [`NEXT_NUMBER`], and which of the agents `$ids` have a push target.
const NEXT_AND_TARGETS: &str = "SELECT VALUE n FROM ONLY counter:notices; \
    SELECT VALUE id FROM $ids WHERE push != NONE";
const RAISE_NEXT: &str = "UPSERT counter:notices SET n = math::max([n ?? 0, $next]) RETURN NONE";
/// The repeat of the notice at a place of `$wanted`, if it was written before
/// ([`Stmt::for_each`]).
const REPEAT: &str = "SELECT VALUE id FROM notice WHERE agent = $wanted[#].agent \
    AND kind = $wanted[#].kind AND task = $wanted[#].task AND source = $wanted[#].source LIMIT 1";
/// How many repeats one request looks for: each lookup reads `$wanted` whole.
const REPEATS: usize = 16;
/// The new notices, in one statement, and the number after the last.
const CREATE_NOTICES: &str = "INSERT INTO notice $rows RETURN NONE; \
    UPSERT counter:notices SET n = $next RETURN NONE";
const READ_POSITION: &str = "SELECT VALUE inbox_read FROM ONLY $id";
const PAGE: &str = "SELECT agent, record::id(id)[1] AS number, kind, \
    (IF task != NONE THEN record::id(task) END) AS task, \
    (IF event != NONE THEN record::id(event) END) AS event, \
    source, health, detail, created_at \
    FROM notice:[$agent, $after_number]>..[$agent, ..] ORDER BY id LIMIT $limit";
const ADVANCE: &str = "UPDATE $id SET inbox_read = math::max([inbox_read ?? 0, $through]) \
    RETURN VALUE inbox_read";
const SET_PUSH: &str = "UPDATE $id SET push = $push RETURN NONE";
/// The target in force after setting `$push` only where there is none. It writes the record
/// either way, so two of these, or one and a plain set, at the same moment conflict and one
/// retries, reading what the other committed.
const SET_PUSH_IF_UNSET: &str =
    "UPDATE $id SET push = IF push = NONE THEN $push ELSE push END RETURN VALUE push";
const PUSH_TARGET: &str = "SELECT VALUE push FROM ONLY $id";
/// The lowest number and earliest creation time per recipient in one read of
/// `notice_push`'s owed entries alone, whatever the inboxes hold.
const OWING: &str = "SELECT agent, math::min(record::id(id)[1]) AS first, \
    time::min(created_at) AS oldest \
    FROM notice WHERE push_pending = true GROUP BY agent";
/// One agent's owed pushes after a number, in number order: a scan of that agent's key range
/// from the number on, as [`PAGE`] reads an inbox, not of `notice_push` from its start, which
/// lists every agent's owed pushes before this one's.
const PENDING_PAGE: &str = "SELECT agent, record::id(id)[1] AS number, kind, \
    (IF task != NONE THEN record::id(task) END) AS task, \
    (IF event != NONE THEN record::id(event) END) AS event, \
    source, health, detail, created_at, push_tries AS tries \
    FROM notice:[$agent, $after_number]>..[$agent, ..] WHERE push_pending = true \
    ORDER BY id LIMIT $limit";
const SETTLE_DONE: &str =
    "UPDATE $ids SET push_pending = false WHERE push_pending = true RETURN NONE";
const SETTLE_FAILED: &str = "UPDATE $ids SET push_tries += 1 WHERE push_pending = true RETURN NONE";
const SETTLE_GAVE_UP: &str = "UPDATE $ids SET push_pending = false, push_gave_up = $at \
    WHERE push_pending = true RETURN NONE";
const BACKLOG: &str = "RETURN { \
    pending: array::len(SELECT VALUE id FROM notice WHERE push_pending = true), \
    gave_up: (SELECT agent, count() AS count, time::max(push_gave_up) AS latest \
        FROM notice WHERE push_gave_up >= $since GROUP BY agent) }";
const PURGE: &str = "DELETE notice WHERE created_at < $before_time RETURN VALUE id";
/// The agents that aren't retired, with what [`unread_inboxes`] says of each.
const LIVE_AGENTS: &str = "SELECT record::id(id) AS key, push, last_seen, inbox_read \
    FROM agent WHERE retired_at = NONE ORDER BY id";
/// How many of one agent's notices are numbered after its read position, up to a limit:
/// the scan of its key range stops there.
const UNREAD: &str = "RETURN array::len(\
    SELECT VALUE id FROM notice:[$agent, $after_number]>..[$agent, ..] LIMIT $limit)";

/// A stored notice, or a stored push target, that doesn't decode: a bug, reported loudly as
/// the source of [`StoreError::Unavailable`].
#[derive(Debug, thiserror::Error)]
pub(crate) enum BadNotice {
    /// A notice row whose fields don't fit their types.
    #[error("a stored notice doesn't decode")]
    Row(#[source] serde_json::Error),
    /// A notice whose recipient isn't an agent id.
    #[error("a stored notice's agent isn't an agent id")]
    Agent(#[source] muster_core::IdError),
    /// A notice whose event key isn't an event id.
    #[error("a stored notice's event isn't an event id")]
    Event,
    /// A notice whose task key isn't a task id.
    #[error("a stored notice's task isn't a task id")]
    Task,
    /// A stored push target that isn't `rex` or `webhook:<name>`.
    #[error("a stored push target isn't one")]
    Push(#[source] muster_core::PushTargetError),
    /// `counter:notices` or a read position outside a notice number's range.
    #[error("a stored notice number is out of range")]
    Number,
}

impl From<BadNotice> for Fail {
    fn from(e: BadNotice) -> Self {
        Self::Store(StoreError::Unavailable(Box::new(e)))
    }
}

/// An agent as [`LIVE_AGENTS`] reads it.
#[derive(Deserialize)]
struct AgentRow {
    key: (String, String),
    push: Option<String>,
    last_seen: Timestamp,
    inbox_read: Option<i64>,
}

/// A notice row as [`PAGE`] reads it.
#[derive(Deserialize)]
struct NoticeRow {
    agent: String,
    number: u64,
    kind: NoticeKind,
    task: Option<(String, u32)>,
    event: Option<String>,
    source: String,
    health: Option<HealthRow>,
    detail: Option<NoticeDetail>,
    created_at: Timestamp,
}

/// An owed push as [`PENDING_PAGE`] reads it.
#[derive(Deserialize)]
struct PendingRow {
    #[serde(flatten)]
    row: NoticeRow,
    tries: i64,
}

/// A recipient as [`OWING`] lists it.
#[derive(Deserialize)]
struct OwingRow {
    agent: String,
    first: u64,
    oldest: Timestamp,
}

/// A `health` notice's change, as stored.
#[derive(Serialize, Deserialize)]
struct HealthRow {
    check: String,
    level: HealthLevel,
    was: HealthLevel,
    detail: String,
}

impl From<&HealthChange> for HealthRow {
    fn from(h: &HealthChange) -> Self {
        Self {
            check: h.check.clone(),
            level: h.level,
            was: h.was,
            detail: h.detail.clone(),
        }
    }
}

impl NoticeRow {
    fn decode(self) -> Result<Notice, BadNotice> {
        let task = match self.task {
            None => None,
            Some((project, number)) => Some(TaskId {
                project: project.parse().map_err(|_| BadNotice::Task)?,
                number: core::num::NonZeroU32::new(number)
                    .map(TaskNumber::new)
                    .ok_or(BadNotice::Task)?,
            }),
        };
        Ok(Notice {
            agent: self.agent.parse().map_err(BadNotice::Agent)?,
            number: NoticeNumber::new(self.number),
            kind: self.kind,
            task,
            event: self
                .event
                .map(|key| EventId::new(key).map_err(|_| BadNotice::Event))
                .transpose()?,
            source: self.source,
            health: self.health.map(|h| HealthChange {
                check: h.check,
                level: h.level,
                was: h.was,
                detail: h.detail,
            }),
            detail: self.detail,
            created_at: self.created_at,
        })
    }
}

/// A `health` change as the object the schema stores, or none.
fn health_json(health: Option<&HealthChange>) -> Result<Option<serde_json::Value>, Fail> {
    health
        .map(|h| serde_json::to_value(HealthRow::from(h)).map_err(BadNotice::Row))
        .transpose()
        .map_err(Fail::from)
}

/// `notice:[agent, number]`.
fn notice_record(agent: &AgentId, number: NoticeNumber) -> Result<RecordId, BadNotice> {
    let number = i64::try_from(number.get()).map_err(|_| BadNotice::Number)?;
    let key: Array = vec![Value::String(agent.to_string()), number.into_value()].into();
    Ok(RecordId::new("notice", key))
}

/// `agent:[machine, name]`.
fn agent_record(id: &AgentId) -> RecordId {
    let key: Array = vec![
        Value::String(id.machine().to_string()),
        Value::String(id.name().to_owned()),
    ]
    .into();
    RecordId::new("agent", key)
}

/// A stored count or position as a notice number: none stored is `none`.
fn number(stored: Option<i64>, none: NoticeNumber) -> Result<NoticeNumber, BadNotice> {
    stored.map_or(Ok(none), |n| {
        u64::try_from(n)
            .map(NoticeNumber::new)
            .map_err(|_| BadNotice::Number)
    })
}

fn as_int(n: NoticeNumber) -> Result<i64, Fail> {
    i64::try_from(n.get()).map_err(|_| BadNotice::Number.into())
}

/// The key that makes a notice written once, `notice_once`'s fields; none for a notice that
/// names no task, which nothing makes once.
type Once = (AgentId, NoticeKind, Option<TaskId>, String);

fn once(notice: &NewNotice) -> Once {
    (
        notice.agent.clone(),
        notice.kind,
        notice.task.clone(),
        notice.source.clone(),
    )
}

/// What [`REPEAT`] looks a notice up by, `notice_once`'s fields.
#[derive(SurrealValue)]
struct WantedRow {
    agent: String,
    kind: String,
    task: Option<RecordId>,
    source: String,
}

impl WantedRow {
    fn of(notice: &NewNotice) -> Self {
        Self {
            agent: notice.agent.to_string(),
            kind: notice.kind.as_str().to_owned(),
            task: notice.task.as_ref().map(task_record),
            source: notice.source.clone(),
        }
    }
}

/// A notice as [`CREATE_NOTICES`] writes it.
#[derive(SurrealValue)]
struct NewRow {
    id: RecordId,
    agent: String,
    kind: String,
    task: Option<RecordId>,
    event: Option<RecordId>,
    source: String,
    health: Option<serde_json::Value>,
    detail: Option<String>,
    created_at: Datetime,
    push_pending: bool,
}

/// Those of `notices` that aren't written yet, each once, in the order given.
async fn unwritten<'a>(tx: &Tx, notices: &'a [NewNotice]) -> Result<Vec<&'a NewNotice>, Fail> {
    let mut seen: BTreeSet<Once> = BTreeSet::new();
    let distinct: Vec<&NewNotice> = notices.iter().filter(|n| seen.insert(once(n))).collect();
    let mut new = Vec::with_capacity(distinct.len());
    for some in distinct.chunks(REPEATS) {
        let wanted: Vec<WantedRow> = some.iter().map(|n| WantedRow::of(n)).collect();
        let lookups = Stmt::for_each(REPEAT, some.len()).bind(WANTED, wanted);
        let mut res = tx.run(lookups).await?;
        for (place, notice) in some.iter().enumerate() {
            let found: Vec<RecordId> = res.take(place)?;
            if found.is_empty() {
                new.push(*notice);
            }
        }
    }
    Ok(new)
}

/// [`crate::Store::write_notices`]: one transaction that reads `counter:notices` and which
/// recipients have a push target, looks for each notice's repeat, creates the rest in order
/// with the next numbers and stores the counter past the last. Each step is one request
/// whatever the number of notices (up to [`REPEATS`]), since the notifier waits for one write
/// before the next: sent one by one, a change set told to eight subscribers took 26 requests
/// (GitHub #260).
pub(crate) async fn write_notices(
    store: &SurrealStore,
    notices: Vec<NewNotice>,
) -> StoreResult<Vec<Notice>> {
    for notice in &notices {
        notice.check()?;
    }
    if notices.is_empty() {
        return Ok(Vec::new());
    }
    let notices = &notices;
    store
        .write(|tx| async move {
            let result = async {
                let agents: BTreeSet<&AgentId> = notices.iter().map(|n| &n.agent).collect();
                let ids: Vec<RecordId> = agents.iter().map(|agent| agent_record(agent)).collect();
                let mut res = tx.run(Stmt::new(NEXT_AND_TARGETS).bind(IDS, ids)).await?;
                let stored: Option<i64> = res.take(0)?;
                let mut next = number(stored, NoticeNumber::FIRST)?.max(NoticeNumber::FIRST);
                // A recipient with a push target owes its notices a push, as read in the same
                // transaction.
                let pushed: Vec<RecordId> = res.take(1)?;
                let new = unwritten(&tx, notices).await?;
                let mut written = Vec::with_capacity(new.len());
                let mut rows = Vec::with_capacity(new.len());
                for notice in new {
                    let WantedRow {
                        agent,
                        kind,
                        task,
                        source,
                    } = WantedRow::of(notice);
                    rows.push(NewRow {
                        id: notice_record(&notice.agent, next)?,
                        agent,
                        kind,
                        task,
                        event: notice
                            .event
                            .as_ref()
                            .map(|e| RecordId::new("event", e.as_str())),
                        source,
                        health: health_json(notice.health.as_ref())?,
                        detail: notice.detail.as_ref().map(|d| d.as_str().to_owned()),
                        created_at: to_datetime(notice.created_at)?,
                        push_pending: pushed.contains(&agent_record(&notice.agent)),
                    });
                    written.push(notice.clone().numbered(next));
                    next = next.next().ok_or(BadNotice::Number)?;
                }
                if !rows.is_empty() {
                    let create = Stmt::new(CREATE_NOTICES).bind(ROWS, rows);
                    tx.run(create.bind(NEXT, as_int(next)?)).await?;
                }
                Ok(written)
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::raise_notice_counter`].
pub(crate) async fn raise_notice_counter(
    store: &SurrealStore,
    next: NoticeNumber,
) -> StoreResult<()> {
    store
        .write(|tx| async move {
            let result = async {
                tx.run(Stmt::new(RAISE_NEXT).bind(NEXT, as_int(next)?))
                    .await?;
                Ok(())
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::notice_counter`].
pub(crate) async fn notice_counter(store: &SurrealStore) -> StoreResult<NoticeNumber> {
    store
        .read(|tx| async move {
            let result = async {
                let mut res = tx.run(Stmt::new(NEXT_NUMBER)).await?;
                let stored: Option<i64> = res.take(0)?;
                Ok(number(stored, NoticeNumber::FIRST)?.max(NoticeNumber::FIRST))
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::inbox`]: the read position and one page, in one snapshot.
pub(crate) async fn inbox(store: &SurrealStore, query: &InboxQuery) -> StoreResult<Inbox> {
    store
        .read(|tx| async move {
            let result = async {
                let mut res = tx
                    .run(Stmt::new(READ_POSITION).bind(ID, agent_record(&query.agent)))
                    .await?;
                let stored: Option<i64> = res.take(0)?;
                let read = number(stored, NoticeNumber::NONE)?;
                let after = query.after.unwrap_or(read);
                // No notice is numbered past `i64::MAX` (`as_int`), so a caller's `after`
                // beyond it is an empty page, not a number the store can't hold.
                let after = i64::try_from(after.get()).unwrap_or(i64::MAX);
                let mut res = tx
                    .run(
                        Stmt::new(PAGE)
                            .bind(AGENT, query.agent.to_string())
                            .bind(AFTER, after)
                            .bind(LIMIT, i64::from(query.limit.get()).saturating_add(1)),
                    )
                    .await?;
                let rows: Vec<serde_json::Value> = res.take(0)?;
                let mut notices = rows
                    .into_iter()
                    .map(|row| {
                        serde_json::from_value::<NoticeRow>(row)
                            .map_err(BadNotice::Row)
                            .and_then(NoticeRow::decode)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let limit = usize::try_from(query.limit.get()).unwrap_or(usize::MAX);
                let more = notices.len() > limit;
                notices.truncate(limit);
                Ok(Inbox {
                    notices,
                    read,
                    more,
                })
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::mark_inbox_read`]. An agent the store hasn't recorded has read nothing,
/// and its position stays there: every request records its agent first, so this is only a
/// caller the store has never seen.
pub(crate) async fn mark_inbox_read(
    store: &SurrealStore,
    ctx: &WriteContext,
    through: NoticeNumber,
    respond: Respond<'_, NoticeNumber>,
) -> StoreResult<Written<NoticeNumber>> {
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                let mut res = tx.run(Stmt::new(NEXT_NUMBER)).await?;
                let stored: Option<i64> = res.take(0)?;
                let next = number(stored, NoticeNumber::FIRST)?.max(NoticeNumber::FIRST);
                if through >= next {
                    return Err(Fail::Store(StoreError::NoticeUnwritten(through)));
                }
                let mut res = tx
                    .run(
                        Stmt::new(ADVANCE)
                            .bind(ID, agent_record(&ctx.agent))
                            .bind(THROUGH, as_int(through)?),
                    )
                    .await?;
                let read: Vec<i64> = res.take(0)?;
                Ok(number(read.first().copied(), NoticeNumber::NONE)?)
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::set_push`].
pub(crate) async fn set_push(
    store: &SurrealStore,
    ctx: &WriteContext,
    target: Option<PushTarget>,
    respond: Respond<'_, Option<PushTarget>>,
) -> StoreResult<Written<Option<PushTarget>>> {
    let target = &target;
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                tx.run(
                    Stmt::new(SET_PUSH)
                        .bind(ID, agent_record(&ctx.agent))
                        .bind(PUSH, target.as_ref().map(ToString::to_string)),
                )
                .await?;
                Ok(target.clone())
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::set_push_if_unset`].
pub(crate) async fn set_push_if_unset(
    store: &SurrealStore,
    ctx: &WriteContext,
    target: PushTarget,
    respond: Respond<'_, Option<PushTarget>>,
) -> StoreResult<Written<Option<PushTarget>>> {
    let target = &target;
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                let mut res = tx
                    .run(
                        Stmt::new(SET_PUSH_IF_UNSET)
                            .bind(ID, agent_record(&ctx.agent))
                            .bind(PUSH, target.to_string()),
                    )
                    .await?;
                // One value for the agent's record; none for an agent never seen.
                let in_force: Vec<Option<String>> = res.take(0)?;
                Ok(in_force
                    .into_iter()
                    .flatten()
                    .next()
                    .map(|t| t.parse::<PushTarget>().map_err(BadNotice::Push))
                    .transpose()?)
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::push_target`].
pub(crate) async fn push_target(
    store: &SurrealStore,
    agent: &AgentId,
) -> StoreResult<Option<PushTarget>> {
    store
        .read(|tx| async move {
            let result = async {
                let mut res = tx
                    .run(Stmt::new(PUSH_TARGET).bind(ID, agent_record(agent)))
                    .await?;
                let stored: Option<String> = res.take(0)?;
                Ok(stored
                    .map(|t| t.parse::<PushTarget>().map_err(BadNotice::Push))
                    .transpose()?)
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::purge_notices`].
pub(crate) async fn purge_notices(store: &SurrealStore, before: Timestamp) -> StoreResult<u64> {
    let before = to_datetime(before).map_err(|e| StoreError::Unavailable(Box::new(e)))?;
    let before = &before;
    store
        .write(|tx| async move {
            let result = async {
                let mut res = tx.run(Stmt::new(PURGE).bind(BEFORE_TIME, *before)).await?;
                let deleted: Vec<Value> = res.take(0)?;
                u64::try_from(deleted.len())
                    .map_err(|_| Fail::Store(StoreError::Unavailable(Box::new(CountOverflow))))
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::owing_recipients`].
pub(crate) async fn owing_recipients(store: &SurrealStore) -> StoreResult<Vec<Owing>> {
    store
        .read(|tx| async move {
            let result = async {
                let mut res = tx.run(Stmt::new(OWING)).await?;
                let rows: Vec<serde_json::Value> = res.take(0)?;
                let mut owing = rows
                    .into_iter()
                    .map(|row| {
                        let row: OwingRow = serde_json::from_value(row).map_err(BadNotice::Row)?;
                        let agent = row.agent.parse().map_err(BadNotice::Agent)?;
                        Ok(Owing {
                            agent,
                            first: NoticeNumber::new(row.first),
                            oldest: row.oldest,
                        })
                    })
                    .collect::<Result<Vec<_>, BadNotice>>()?;
                owing.sort_unstable_by(|a, b| a.agent.cmp(&b.agent));
                Ok(owing)
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::pending_pushes`].
pub(crate) async fn pending_pushes(
    store: &SurrealStore,
    agent: &AgentId,
    after: NoticeNumber,
    limit: core::num::NonZeroU32,
) -> StoreResult<Vec<PendingPush>> {
    // No notice is numbered past `i64::MAX`, so an `after` beyond it is an empty page.
    let after = i64::try_from(after.get()).unwrap_or(i64::MAX);
    store
        .read(|tx| async move {
            let result = async {
                let mut res = tx
                    .run(
                        Stmt::new(PENDING_PAGE)
                            .bind(AGENT, agent.to_string())
                            .bind(AFTER, after)
                            .bind(LIMIT, i64::from(limit.get())),
                    )
                    .await?;
                let rows: Vec<serde_json::Value> = res.take(0)?;
                let pending = rows
                    .into_iter()
                    .map(|row| {
                        let row: PendingRow =
                            serde_json::from_value(row).map_err(BadNotice::Row)?;
                        Ok(PendingPush {
                            tries: u32::try_from(row.tries).map_err(|_| BadNotice::Number)?,
                            notice: row.row.decode()?,
                        })
                    })
                    .collect::<Result<Vec<_>, BadNotice>>()?;
                Ok(pending)
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::settle_pushes`].
pub(crate) async fn settle_pushes(
    store: &SurrealStore,
    agent: &AgentId,
    numbers: &[NoticeNumber],
    settled: PushSettled,
) -> StoreResult<()> {
    if numbers.is_empty() {
        return Ok(());
    }
    let ids = numbers
        .iter()
        .map(|n| notice_record(agent, *n))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| StoreError::Unavailable(Box::new(e)))?;
    let ids = &ids;
    store
        .write(|tx| async move {
            let result = async {
                let stmt = match settled {
                    PushSettled::Done => Stmt::new(SETTLE_DONE),
                    PushSettled::Failed => Stmt::new(SETTLE_FAILED),
                    PushSettled::GaveUp(at) => Stmt::new(SETTLE_GAVE_UP).bind(AT, to_datetime(at)?),
                };
                tx.run(stmt.bind(IDS, ids.clone())).await?;
                Ok(())
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::push_backlog`].
pub(crate) async fn push_backlog(
    store: &SurrealStore,
    since: Timestamp,
) -> StoreResult<PushBacklog> {
    let since = to_datetime(since).map_err(|e| StoreError::Unavailable(Box::new(e)))?;
    let since = &since;
    store
        .read(|tx| async move {
            let result = async {
                let mut res = tx.run(Stmt::new(BACKLOG).bind(SINCE, *since)).await?;
                let row: Option<serde_json::Value> = res.take(0)?;
                Ok(row
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(BadNotice::Row)?
                    .unwrap_or_default())
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::unread_inboxes`]: the agents that aren't retired, then a count of each
/// one's key range past its read position, in one snapshot.
pub(crate) async fn unread_inboxes(store: &SurrealStore) -> StoreResult<Vec<UnreadInbox>> {
    store
        .read(|tx| async move {
            let result = async {
                let mut res = tx.run(Stmt::new(LIVE_AGENTS)).await?;
                let rows: Vec<serde_json::Value> = res.take(0)?;
                let mut unread = Vec::new();
                for row in rows {
                    let row: AgentRow = serde_json::from_value(row).map_err(BadNotice::Row)?;
                    let (machine, name) = row.key;
                    let agent: AgentId = format!("{machine}:{name}")
                        .parse()
                        .map_err(BadNotice::Agent)?;
                    let read = number(row.inbox_read, NoticeNumber::NONE)?;
                    let mut res = tx
                        .run(
                            Stmt::new(UNREAD)
                                .bind(AGENT, agent.to_string())
                                .bind(AFTER, as_int(read)?)
                                .bind(LIMIT, i64::from(UNREAD_COUNTED)),
                        )
                        .await?;
                    let count: Option<u64> = res.take(0)?;
                    let Some(count) = count.filter(|n| *n > 0) else {
                        continue;
                    };
                    unread.push(UnreadInbox {
                        agent,
                        unread: count,
                        push: row
                            .push
                            .map(|p| p.parse().map_err(BadNotice::Push))
                            .transpose()?,
                        last_seen: row.last_seen,
                    });
                }
                Ok(unread)
            }
            .await;
            (tx, result)
        })
        .await
}

#[cfg(test)]
#[path = "notice_tests.rs"]
mod notice_tests;
