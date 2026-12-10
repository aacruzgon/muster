//! The notices' store methods: the inbox, the read position and the push target
//! (docs/notices.md). K11 declares them; R4 builds them here, with the `notice` table and
//! its migration (docs/roadmap.md, Phase 3). Until then each answers
//! [`NotImplemented`], as an unavailable store.

use muster_core::{AgentId, NewNotice, Notice, NoticeNumber, PushTarget};

use crate::surreal::SurrealStore;
use crate::{
    Inbox, InboxQuery, NotImplemented, PendingTask, Respond, StoreError, StoreResult, WriteContext,
    Written,
};

/// R4's operation `operation`, until it lands.
fn pending<T>(operation: &'static str) -> StoreResult<T> {
    Err(StoreError::Unavailable(Box::new(NotImplemented {
        task: PendingTask::R4,
        operation,
    })))
}

/// [`crate::Store::write_notices`].
#[expect(clippy::unused_async, reason = "R4 builds it")]
pub(crate) async fn write_notices(
    _store: &SurrealStore,
    _notices: Vec<NewNotice>,
) -> StoreResult<Vec<Notice>> {
    pending("write_notices")
}

/// [`crate::Store::raise_notice_counter`].
#[expect(clippy::unused_async, reason = "R4 builds it")]
pub(crate) async fn raise_notice_counter(
    _store: &SurrealStore,
    _next: NoticeNumber,
) -> StoreResult<()> {
    pending("raise_notice_counter")
}

/// [`crate::Store::inbox`].
#[expect(clippy::unused_async, reason = "R4 builds it")]
pub(crate) async fn inbox(_store: &SurrealStore, _query: &InboxQuery) -> StoreResult<Inbox> {
    pending("inbox")
}

/// [`crate::Store::mark_inbox_read`].
#[expect(clippy::unused_async, reason = "R4 builds it")]
pub(crate) async fn mark_inbox_read(
    _store: &SurrealStore,
    _ctx: &WriteContext,
    _through: NoticeNumber,
    _respond: Respond<'_, NoticeNumber>,
) -> StoreResult<Written<NoticeNumber>> {
    pending("mark_inbox_read")
}

/// [`crate::Store::set_push`].
#[expect(clippy::unused_async, reason = "R4 builds it")]
pub(crate) async fn set_push(
    _store: &SurrealStore,
    _ctx: &WriteContext,
    _target: Option<PushTarget>,
    _respond: Respond<'_, Option<PushTarget>>,
) -> StoreResult<Written<Option<PushTarget>>> {
    pending("set_push")
}

/// [`crate::Store::push_target`].
#[expect(clippy::unused_async, reason = "R4 builds it")]
pub(crate) async fn push_target(
    _store: &SurrealStore,
    _agent: &AgentId,
) -> StoreResult<Option<PushTarget>> {
    pending("push_target")
}
