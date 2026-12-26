//! What the bodies of all writes together may hold in memory, however many come at once.
//! Imports have a gate of their own ([`super::ImportGate`]).

use core::time::Duration;
use std::sync::{Arc, Mutex, PoisonError};

use axum::body::{Body, Bytes, HttpBody as _};
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;
use muster_core::ExitCode;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;

use super::support::{Head, MAX_BODY, Unread, discard, read_body, receive};
use crate::compression::{decompress, request_coding};
use crate::error::{ApiError, ApiResult};

/// The largest body that takes room among the small ones. A renewal, a claim and most notes are
/// far under it, so none of them waits for a large write.
pub(super) const SMALL: usize = 64 << 10;

/// The room small bodies share: 128 of the largest, and thousands of ordinary ones.
const SMALL_ROOM: usize = 128 * SMALL;

/// The room larger bodies share: four of the largest. A write takes several times its body's
/// size while it is read and stored (docs/operations.md, "SurrealDB at N4's scale").
const LARGE_ROOM: usize = 4 * MAX_BODY;

/// How long a write waits for room. It leaves 1.5 s of the 2.5 s the CLI gives an attempt, as a
/// page's wait does.
const WAIT: Duration = Duration::from_secs(1);

/// How long a body may take to arrive. It holds its room meanwhile, so one that stalls must not
/// keep it. The CLI gives a whole request half of this.
const ARRIVAL: Duration = Duration::from_secs(10);

/// How many refused bodies are taken from their clients at once: the kernel's buffers for them
/// count as `musterd`'s memory, and writes that come together are refused together.
const DISCARDS: usize = 4;

/// How long a refused body waits for its turn to be taken. With [`WAIT`] it ends inside the
/// 2.5 s the CLI gives an attempt, so that the CLI reads a busy answer and doesn't time out.
const DISCARD_WAIT: Duration = Duration::from_secs(1);

/// The room for the bodies of writes. A write takes its part before its body is read, so the
/// body of one that waits is still with its client, and keeps it until its handler is done
/// ([`keep_room`]).
#[derive(Debug)]
pub(crate) struct WriteGate {
    small: Arc<Semaphore>,
    large: Arc<Semaphore>,
    discards: Arc<Semaphore>,
}

impl Default for WriteGate {
    fn default() -> Self {
        Self {
            small: Arc::new(Semaphore::new(SMALL_ROOM)),
            large: Arc::new(Semaphore::new(LARGE_ROOM)),
            discards: Arc::new(Semaphore::new(DISCARDS)),
        }
    }
}

impl WriteGate {
    /// The body of a write, decompressed, once there is room for it.
    ///
    /// # Errors
    /// Busy when no room comes free in time or the body takes too long to arrive, and
    /// [`read_body`]'s refusals.
    pub(super) async fn read(&self, unread: Unread) -> ApiResult<(Head, Bytes)> {
        let Unread { head, body } = unread;
        let held = head.parts.extensions.get::<Held>().cloned();
        let held =
            held.ok_or_else(|| ApiError::internal("a write has nowhere to keep its room"))?;
        let coded = request_coding(&head.parts.headers)?.is_some();
        let size = size_of(&body);
        let room = match (size <= SMALL, coded) {
            (true, false) => self.small_room(size).await,
            (true, true) => self.small_room(SMALL).await,
            (false, false) => self.large_room(size.min(MAX_BODY)).await,
            // Its size once decompressed isn't known yet.
            (false, true) => self.large_room(MAX_BODY).await,
        };
        let mut room = match room {
            Ok(room) => room,
            Err(busy) => {
                self.discard(body).await;
                return Err(busy);
            }
        };
        let bytes = if size > SMALL {
            arrive(read_body(&head.parts.headers, body, MAX_BODY)).await?
        } else {
            let (coding, received) = arrive(receive(&head.parts.headers, body, MAX_BODY)).await?;
            match coding.map(|coding| (coding, decompress(coding, &received, SMALL))) {
                None => received,
                Some((_, Ok(plain))) => plain.into(),
                // It holds more than it seemed to, or can't be read, which the second try says.
                Some((coding, Err(_))) => {
                    // It waits with the large ones, so it keeps no small write waiting. Its
                    // 64 KiB at most and its connection's buffers count in neither room
                    // meanwhile, about 148 KiB in all as measured on macOS: only the number of
                    // connections bounds them.
                    drop(room);
                    room = self.large_room(MAX_BODY).await?;
                    decompress(coding, &received, MAX_BODY)?.into()
                }
            }
        };
        fit(&mut room, bytes.len());
        held.keep(room);
        Ok((head, bytes))
    }

    async fn small_room(&self, bytes: usize) -> ApiResult<OwnedSemaphorePermit> {
        let room = take(&self.small, bytes, WAIT).await;
        room.ok_or_else(|| busy("too many writes at once: try again"))
    }

    async fn large_room(&self, bytes: usize) -> ApiResult<OwnedSemaphorePermit> {
        let room = take(&self.large, bytes, WAIT).await;
        room.ok_or_else(|| busy("too many large writes at once: try again"))
    }

    /// Takes a refused body from its client, so that the client reads the answer. A large one
    /// that gets no turn is left, and its client may see only that the connection closed.
    pub(crate) async fn discard(&self, body: Body) {
        let _turn = if size_of(&body) > SMALL {
            let Some(turn) = take(&self.discards, 1, DISCARD_WAIT).await else {
                return;
            };
            Some(turn)
        } else {
            None
        };
        let _ = timeout(ARRIVAL, discard(body, MAX_BODY)).await;
    }
}

#[cfg(test)]
impl WriteGate {
    /// The bytes there is room for: of small bodies, then of larger ones.
    pub(super) fn free(&self) -> (usize, usize) {
        let free = [&self.small, &self.large].map(|gate| gate.available_permits());
        (free[0], free[1])
    }

    /// All the room of small bodies.
    pub(super) async fn fill_small(&self) -> OwnedSemaphorePermit {
        take(&self.small, SMALL_ROOM, WAIT).await.unwrap()
    }

    /// All the room of large bodies.
    pub(super) async fn fill(&self) -> OwnedSemaphorePermit {
        take(&self.large, LARGE_ROOM, WAIT).await.unwrap()
    }

    /// Every turn to take a refused body.
    pub(super) async fn take_discards(&self) -> OwnedSemaphorePermit {
        take(&self.discards, DISCARDS, WAIT).await.unwrap()
    }
}

/// The bytes `body` says it has; one that doesn't say may have any number.
fn size_of(body: &Body) -> usize {
    let exact = body.size_hint().exact();
    exact.map_or(usize::MAX, |n| usize::try_from(n).unwrap_or(usize::MAX))
}

/// `n` of `gate`'s permits, in the order they are asked for, if they come free in `wait`.
async fn take(gate: &Arc<Semaphore>, n: usize, wait: Duration) -> Option<OwnedSemaphorePermit> {
    // No write asks for more than fits, and the semaphore is never closed: only the wait runs
    // out.
    let n = u32::try_from(n).ok()?;
    let permits = timeout(wait, Arc::clone(gate).acquire_many_owned(n)).await;
    permits.ok()?.ok()
}

/// Gives back what a body of `bytes` doesn't need of `room`.
fn fit(room: &mut OwnedSemaphorePermit, bytes: usize) {
    drop(room.split(room.num_permits().saturating_sub(bytes)));
}

/// `body`, if it arrives in time.
async fn arrive<T>(body: impl Future<Output = ApiResult<T>>) -> ApiResult<T> {
    let late = |_| busy("the request took too long to arrive: try again");
    timeout(ARRIVAL, body).await.map_err(late)?
}

/// A refusal of a write that wrote nothing and may be sent again (503, exit 5).
fn busy(why: &'static str) -> ApiError {
    ApiError::new(ExitCode::Busy, why)
}

/// Where a request keeps its room while its handler runs, in the request's extensions.
#[derive(Debug, Clone, Default)]
struct Held(Arc<Mutex<Option<OwnedSemaphorePermit>>>);

impl Held {
    fn keep(&self, room: OwnedSemaphorePermit) {
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *held = Some(room);
    }
}

/// Keeps the room a write takes until its handler is done or its client has gone: the store
/// holds the body until its transaction ends.
pub(super) async fn keep_room(mut request: Request, next: Next) -> Response {
    let held = Held::default();
    request.extensions_mut().insert(held.clone());
    let response = next.run(request).await;
    drop(held);
    response
}
