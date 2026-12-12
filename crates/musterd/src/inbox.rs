//! An agent's inbox as `GET /v1/inbox` answers it (docs/notices.md, "Fetching"): its notices
//! after a number, oldest first, at most [`muster_core::INBOX_PAGE`], with its read position;
//! and the long poll, which holds a request with nothing to answer until the notifier writes
//! a notice for the caller or the wait runs out. R4.

use core::num::NonZeroU32;

use muster_api::{InboxPage, NoticeView};
use muster_core::{AgentId, INBOX_PAGE, InboxWait, Notice, NoticeNumber, summary};
use muster_store::{Inbox, InboxQuery, Store, StoreResult};

use crate::AppState;

/// The view of a notice, with the summary `musterd` gives it.
pub fn view(notice: &Notice) -> NoticeView {
    NoticeView::new(notice, summary(notice))
}

/// The page `GET /v1/inbox` answers.
pub fn page(inbox: &Inbox) -> InboxPage {
    InboxPage {
        notices: inbox.notices.iter().map(view).collect(),
        read: inbox.read,
        more: inbox.more,
    }
}

/// One page of `agent`'s inbox after `after` (its read position when absent). With nothing
/// to answer and a `wait`, it waits until the notifier writes a notice, reading again each
/// time one is written, and answers what it then finds, empty when the wait runs out. It
/// watches for writes before its first read, so a notice written between the read and the
/// wait is never missed. A stop ([`AppState::stop`]) ends the wait at once, with what there is,
/// so a long poll doesn't hold up the server's graceful drain (GitHub #216).
///
/// # Errors
/// The store's.
pub async fn read<S: Store>(
    state: &AppState<S>,
    agent: &AgentId,
    after: Option<NoticeNumber>,
    wait: Option<InboxWait>,
) -> StoreResult<Inbox> {
    let mut written = state.notices().watch();
    let query = InboxQuery {
        agent: agent.clone(),
        after,
        limit: NonZeroU32::new(INBOX_PAGE).unwrap_or(NonZeroU32::MIN),
    };
    let wait = wait
        .and_then(|w| core::time::Duration::try_from(w.get()).ok())
        .unwrap_or_default();
    let deadline = tokio::time::Instant::now() + wait;
    let stopping = state.stopping();
    tokio::pin!(stopping);
    loop {
        let inbox = state.store().inbox(&query).await?;
        if !inbox.notices.is_empty() || tokio::time::Instant::now() >= deadline {
            return Ok(inbox);
        }
        tokio::select! {
            woken = tokio::time::timeout_at(deadline, written.changed()) => match woken {
                Ok(Ok(())) => {}
                // The wait ran out, or the notifier's hub went away: answer what there is.
                Ok(Err(_)) | Err(_) => return state.store().inbox(&query).await,
            },
            // The server is stopping: answer what there is rather than hold up its drain.
            () = &mut stopping => return Ok(inbox),
        }
    }
}
