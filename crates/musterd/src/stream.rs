//! `GET /v1/stream`, the server-sent event stream of task changes (docs/cli-and-api.md, "The
//! HTTP API"): task R4.
//!
//! The stream follows the change feed as the notifier does (ADR 0004), by the same rule
//! ([`crate::feed`]): every [`crate::notifier::POLL`] it reads from
//! [`crate::notifier::OVERLAP`] before the newest stamp it has sent and drops the change sets
//! it already sent, so a commit that becomes visible late is sent then rather than skipped.
//! Each item is one event of a change set, as a
//! [`StreamItem`]: its `cursor` is the change set's stamp and the event's place in it,
//! `<stamp>.<index>`.
//!
//! **What resumes it** (D4's finding 7). A standard SSE client sends back, as
//! `Last-Event-ID`, the SSE `id` of the last item it got, so the SSE `id` is the item's
//! `cursor`: what a client sends back is what resumes the stream. The event's own id is in
//! the item's `entry.id`. A resumed stream reads from the overlap before the cursor and
//! sends every event there but those at or before the cursor in its own change set, so it
//! repeats rather than skips; a client drops a repeat by `entry.id`. With no
//! `Last-Event-ID`, the stream starts at the clock.
//!
//! An old `Last-Event-ID` can be far behind: up to the feed's 30 days. The stream catches up
//! one page of change sets ([`PAGE`]) at a time, as the client takes them, so what it holds
//! is at most one page's events, never the feed between the cursor and now. While pages
//! come back full it reads the next one at once, and it goes back to the overlap once a page
//! comes back short or it reaches [`crate::notifier::CATCH_UP_SPAN`] past the newest stamp
//! read when it last went back, so a commit that a full page passed before it was visible is
//! still sent (GitHub #259). It never reads before where it started: the overlap before the
//! cursor, or the clock.
//!
//! **Its reads of the feed** go through the feed's store ([`AppState::feed_store`]), the
//! notifier's connection in `musterd serve`, not the requests', and each stream sizes its own
//! pages by the change sets it read ([`Store::changes_since_paged`]): a reply past the SDK's
//! limit resets the connection it came on and fails every call in flight there (GitHub #459).
//! A read cut short by a page that failed goes on from its last change set at once
//! ([`crate::feed::Follower::sort_read`]).
//!
//! **A stop ends it.** When `musterd` stops ([`AppState::stop`]), the stream ends, so the
//! graceful drain doesn't wait on a stream that never would (GitHub #216); a client
//! reconnects with its `Last-Event-ID` once `musterd` is back.

use core::convert::Infallible;
use core::time::Duration;
use std::collections::VecDeque;

use axum::Router;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::stream::{self, Stream, StreamExt as _};
use muster_api::{HistoryView, StreamItem};
use muster_core::{ExitCode, Versionstamp};
use muster_store::{FeedPaging, Store};

use crate::AppState;
use crate::error::{ApiError, ApiResult};
use crate::feed::{Follower, Page};
use crate::notifier::{OVERLAP, PAGE, POLL};

/// The stream route, which `lib.rs` merges beside D2's `/v1` routes.
pub fn router<S: Store + 'static>() -> Router<AppState<S>> {
    Router::new().route(
        "/v1/stream",
        get(stream_events::<S>).fallback(crate::not_found),
    )
}

/// Where a stream item stands: its change set's stamp, and its place among that set's
/// events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cursor {
    /// The change set's stamp.
    pub stamp: Versionstamp,
    /// The event's index in it, from 0.
    pub index: usize,
}

impl Cursor {
    /// `<stamp>.<index>`.
    pub fn text(self) -> String {
        format!("{}.{}", self.stamp.get(), self.index)
    }

    /// Reads `<stamp>.<index>`.
    pub fn parse(text: &str) -> Option<Self> {
        let (stamp, index) = text.trim().split_once('.')?;
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        if !digits(stamp) || !digits(index) {
            return None;
        }
        Some(Self {
            stamp: Versionstamp::from_raw(stamp.parse().ok()?),
            index: index.parse().ok()?,
        })
    }
}

/// The stream's own state between reads.
struct Follow<S> {
    state: AppState<S>,
    /// Its place in the change feed.
    feed: Follower,
    /// How many change sets its pages of the feed ask for: its own, sized by what it read.
    paging: FeedPaging,
    resume: Option<Cursor>,
    ready: VecDeque<Event>,
    started: bool,
}

impl<S: Store + 'static> Follow<S> {
    /// A stream from the overlap before `resume`, or with none from the clock.
    fn new(state: AppState<S>, resume: Option<Cursor>) -> Self {
        // The newest stamp known to have been read ([`Follower::new`]): the cursor, which a
        // read returned, or with none the starting point itself.
        let start = Versionstamp::at(state.now()).unwrap_or(Versionstamp::ZERO);
        let (first, seen) = resume.map_or((start, start), |cursor| {
            (cursor.stamp.saturating_sub(OVERLAP), cursor.stamp)
        });
        Self {
            state,
            feed: Follower::new(first, seen),
            paging: FeedPaging::new(),
            resume,
            ready: VecDeque::new(),
            started: false,
        }
    }

    /// Reads one page of the feed: past the last full page while it catches up, otherwise
    /// from the overlap before the newest stamp sent ([`Follower::since`]).
    async fn read(&mut self) -> Result<(), muster_store::StoreError> {
        let since = self.feed.since();
        let page = self
            .state
            .feed_store()
            .changes_since_paged(since, PAGE, &self.paging)
            .await?;
        let Page { fresh, end } = self.feed.sort_read(page, self.paging.cut_short());
        for set in fresh {
            self.feed.delivered(set.versionstamp);
            for (index, entry) in set.entries.iter().enumerate() {
                let cursor = Cursor {
                    stamp: set.versionstamp,
                    index,
                };
                if self
                    .resume
                    .is_some_and(|r| r.stamp == cursor.stamp && cursor.index <= r.index)
                {
                    continue;
                }
                let Ok(view) = HistoryView::try_from(entry) else {
                    tracing::error!(event = %entry.id, "an event the stream can't show");
                    continue;
                };
                let item = StreamItem {
                    cursor: cursor.text(),
                    entry: view,
                };
                if let Ok(event) = Event::default().id(cursor.text()).json_data(&item) {
                    self.ready.push_back(event);
                }
            }
        }
        self.feed.finish(end);
        Ok(())
    }
}

/// `GET /v1/stream`.
async fn stream_events<S: Store + 'static>(
    State(state): State<AppState<S>>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let resume = match headers.get("last-event-id") {
        None => None,
        Some(value) => Some(value.to_str().ok().and_then(Cursor::parse).ok_or_else(|| {
            ApiError::new(
                ExitCode::BadInput,
                "Last-Event-ID isn't a stream cursor, <stamp>.<index>",
            )
        })?),
    };
    let stopping = state.stopping();
    let follow = Follow::new(state, resume);
    Ok(Sse::new(events(follow).take_until(stopping))
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response())
}

fn events<S: Store + 'static>(
    follow: Follow<S>,
) -> impl Stream<Item = Result<Event, Infallible>> + Send {
    stream::unfold(follow, |mut follow| async move {
        loop {
            if let Some(event) = follow.ready.pop_front() {
                return Some((Ok(event), follow));
            }
            if follow.started && follow.feed.catching_up().is_none() {
                tokio::time::sleep(POLL).await;
            }
            follow.started = true;
            if let Err(error) = follow.read().await {
                tracing::warn!(%error, "the stream's read failed; it tries again");
            }
        }
    })
}

#[cfg(test)]
mod tests;
