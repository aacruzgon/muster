//! `GET /v1/stream`, the server-sent event stream of task changes (docs/cli-and-api.md, "The
//! HTTP API"): task R4.
//!
//! The stream follows the change feed as the notifier does (ADR 0004): every
//! [`crate::notifier::POLL`] it reads from [`crate::notifier::OVERLAP`] before the newest stamp
//! it has sent and drops the change sets it already sent, so a commit that becomes visible
//! late is sent then rather than skipped. Each item is one event of a change set, as a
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
//! is at most one page's events, never the feed between the cursor and now.
//!
//! **A stop ends it.** When `musterd` stops ([`AppState::stop`]), the stream ends, so the
//! graceful drain doesn't wait on a stream that never would (GitHub #216); a client
//! reconnects with its `Last-Event-ID` once `musterd` is back.

use core::convert::Infallible;
use core::time::Duration;
use std::collections::{BTreeSet, VecDeque};

use axum::Router;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::stream::{self, Stream, StreamExt as _};
use muster_api::{HistoryView, StreamItem};
use muster_core::{ExitCode, Versionstamp};
use muster_store::Store;

use crate::AppState;
use crate::error::{ApiError, ApiResult};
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
    first: Versionstamp,
    /// Where the next read starts while the stream catches up: past the last full page.
    catching_up: Option<Versionstamp>,
    newest: Option<Versionstamp>,
    sent: BTreeSet<Versionstamp>,
    resume: Option<Cursor>,
    ready: VecDeque<Event>,
    started: bool,
}

impl<S: Store + 'static> Follow<S> {
    /// Reads one page of the feed: past the last full page while it catches up, otherwise
    /// from the overlap before the newest stamp sent.
    async fn read(&mut self) -> Result<(), muster_store::StoreError> {
        let since = self.catching_up.unwrap_or_else(|| {
            self.newest
                .map_or(self.first, |n| n.saturating_sub(OVERLAP))
        });
        let page = self.state.store().changes_since(since, PAGE).await?;
        let full = page.len() >= usize::try_from(PAGE.get()).unwrap_or(usize::MAX);
        let last = page.last().map(|set| set.versionstamp);
        for set in page {
            if !self.sent.insert(set.versionstamp) {
                continue;
            }
            self.newest = Some(
                self.newest
                    .map_or(set.versionstamp, |n| n.max(set.versionstamp)),
            );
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
        self.catching_up = last.and_then(Versionstamp::next).filter(|_| full);
        if let Some(newest) = self.newest {
            let floor = newest.saturating_sub(OVERLAP);
            self.sent.retain(|s| *s >= floor);
        }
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
    let first = match resume {
        Some(cursor) => cursor.stamp.saturating_sub(OVERLAP),
        None => Versionstamp::at(state.now()).unwrap_or(Versionstamp::ZERO),
    };
    let stopping = state.stopping();
    let follow = Follow {
        state,
        first,
        catching_up: None,
        newest: None,
        sent: BTreeSet::new(),
        resume,
        ready: VecDeque::new(),
        started: false,
    };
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
            if follow.started && follow.catching_up.is_none() {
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
