//! The `/v1` routes over the `Store` trait, following `muster_api::OPERATIONS`: task D2
//! (docs/roadmap.md). `lib.rs` merges [`router`] into the server and puts the peer and token
//! checks in front of it, so a handler here sees only a request from an allowed peer with a
//! machine's token, and a [`crate::auth::Caller`] in its extensions.
//!
//! # One table
//!
//! [`router`] is built from `OPERATIONS` itself: it walks the table, and for each operation
//! asks `handler` for the function that serves its `operationId`. So no route exists that
//! the table doesn't list, and an operation with no handler answers an internal error
//! (which a test refuses) rather than not existing. The operations other tasks serve are
//! listed in [`SERVED_ELSEWHERE`].
//!
//! # What every handler does
//!
//! - It starts with `support::Seen`: the agent is recorded (`touch_agent`), unless the
//!   request is a passive read (`Muster-Agent-Passive`, a `GET` only).
//! - A read parses its parameters into `muster_api`'s parameter types and calls the store.
//! - A write is a `support::Write`: room for its body (`bodies`), the `Idempotency-Key` (a
//!   quoted string), a SHA-256 of the request's method, path, query, agent and body, and the
//!   body parsed into its `muster_api` type (the hash covers that type written back, so
//!   requests that mean the same thing hash the same), whose fields are `muster-core` types, so
//!   a bad lease, project name or note kind is refused as bad input before the store sees it.
//!   The agent in the store's `WriteContext` is the caller's `Muster-Agent`, whose machine is
//!   the token's; nothing in a body names an actor. The store keeps the response it is given
//!   with the write, so a repeat of the same key and request gets the first answer back
//!   unchanged (docs/concurrency.md, "Retries and timeouts"); the same key with another request
//!   is refused (422, exit 1).
//! - Every store error becomes its problem and exit code ([`crate::error::ApiError`]); a
//!   busy answer carries `Retry-After`.
//!
//! # Statuses
//!
//! A write that creates something (a task, an edge, a note, a project) answers `201`; a
//! write that removes (`unlink`, `unsubscribe` and `clearPush`) answers
//! `204`; every other answer is `200`.

use axum::Router;
use axum::handler::Handler;
use axum::middleware;
use axum::routing::{MethodRouter, delete, get, patch, post};
use muster_api::{Method, OPERATIONS, Operation};
use muster_store::Store;

use crate::AppState;
use crate::error::ApiError;

mod agents;
mod bodies;
mod claims;
mod export;
mod import;
mod later;
mod links;
mod machines;
mod meta;
mod notices;
mod procedures;
mod projects;
mod roadmap;
mod similar;
mod support;
mod tasks;

pub(super) use support::validate_query;
/// The export's encoder and the import's decoder, for the round trip `verify` checks.
#[cfg(test)]
pub(crate) use {export::lines as export_lines, import::decode as decode_import};

#[cfg(test)]
mod tests;

pub(crate) use bodies::WriteGate;
pub(crate) use import::ImportGate;
pub(crate) use machines::Reports;
pub(crate) use tasks::{PageGate, SearchGate};

/// The operations of `OPERATIONS` that another task serves, merged beside these routes by
/// `lib.rs`: `GET /v1/doctor` is O2's (`doctor::router`) and `GET /v1/stream` is R4's
/// (`stream::router`).
pub const SERVED_ELSEWHERE: [&str; 2] = ["doctor", "streamEvents"];

/// The `/v1` routes: one for each operation in `OPERATIONS`, bar [`SERVED_ELSEWHERE`].
/// Operations on one path share it, one method each.
pub fn router<S: Store + 'static>() -> Router<AppState<S>> {
    OPERATIONS
        .iter()
        .filter(|op| !SERVED_ELSEWHERE.contains(&op.id))
        .fold(Router::new(), |router, op| {
            router.route(&format!("/v1{}", op.path), handler::<S>(op))
        })
        .layer(middleware::from_fn(bodies::keep_room))
}

/// What serves an operation: its handler, on its method.
fn handler<S: Store + 'static>(op: &Operation) -> MethodRouter<AppState<S>> {
    match op.id {
        "readyTasks" => bind(op.method, tasks::ready::<S>),
        "listTasks" => bind(op.method, tasks::list::<S>),
        "searchTasks" => bind(op.method, tasks::search::<S>),
        "showTask" => bind(op.method, tasks::show::<S>),
        "graphTask" => bind(op.method, tasks::graph::<S>),
        "createTask" => bind(op.method, tasks::create::<S>),
        "editTask" => bind(op.method, tasks::edit::<S>),
        "linkTask" => bind(op.method, links::link::<S>),
        "unlinkTask" => bind(op.method, links::unlink::<S>),
        "claimTask" => bind(op.method, claims::claim::<S>),
        "claimNext" => bind(op.method, claims::claim_next::<S>),
        "renewTask" => bind(op.method, claims::renew::<S>),
        "releaseTask" => bind(op.method, claims::release::<S>),
        "closeTask" => bind(op.method, claims::close::<S>),
        "blockTask" => bind(op.method, claims::block::<S>),
        "unblockTask" => bind(op.method, claims::unblock::<S>),
        "reopenTask" => bind(op.method, claims::reopen::<S>),
        "deferTask" => bind(op.method, claims::defer::<S>),
        "addNote" => bind(op.method, claims::add_note::<S>),
        "listEvents" => bind(op.method, later::events),
        "getRoadmap" => bind(op.method, roadmap::read::<S>),
        "changeRoadmap" => bind(op.method, roadmap::change::<S>),
        "listProjects" => bind(op.method, projects::list::<S>),
        "graphProject" => bind(op.method, projects::graph::<S>),
        "addProject" => bind(op.method, projects::add::<S>),
        "mapRepo" => bind(op.method, projects::map_repo::<S>),
        "subscribe" => bind(op.method, projects::subscribe::<S>),
        "listSubscriptions" => bind(op.method, projects::list_subscriptions::<S>),
        "unsubscribe" => bind(op.method, projects::unsubscribe::<S>),
        "listInbox" => bind(op.method, notices::list_inbox::<S>),
        "markInboxRead" => bind(op.method, notices::mark_inbox_read::<S>),
        "getPush" => bind(op.method, notices::get_push::<S>),
        "setPush" => bind(op.method, notices::set_push::<S>),
        "clearPush" => bind(op.method, notices::clear_push::<S>),
        "listAgents" => bind(op.method, agents::list::<S>),
        "reportMachine" => bind(op.method, machines::report::<S>),
        "listMachines" => bind(op.method, machines::list::<S>),
        "importTasks" => bind(op.method, import::import::<S>),
        "exportTasks" => bind(op.method, export::export::<S>),
        "serverStatus" => bind(op.method, meta::status::<S>),
        "defineProcedure" => bind(op.method, procedures::define::<S>),
        "listProcedures" => bind(op.method, procedures::list::<S>),
        "getProcedure" => bind(op.method, procedures::show::<S>),
        "startProcedure" => bind(op.method, procedures::start::<S>),
        "detachProcedure" => bind(op.method, procedures::detach::<S>),
        "reportStep" => bind(op.method, procedures::report::<S>),
        "checkGate" => bind(op.method, procedures::gate::<S>),
        "listRuns" => bind(op.method, procedures::runs::<S>),
        "raiseDecision" => bind(op.method, procedures::raise::<S>),
        "answerDecision" => bind(op.method, procedures::answer::<S>),
        _ => bind(op.method, unrouted),
    }
}

/// `handler` on `method`.
fn bind<S, H, T>(method: Method, handler: H) -> MethodRouter<AppState<S>>
where
    S: Store + 'static,
    H: Handler<T, AppState<S>>,
    T: 'static,
{
    match method {
        Method::Get => get(handler),
        Method::Post => post(handler),
        Method::Patch => patch(handler),
        Method::Delete => delete(handler),
    }
}

/// What an operation with no handler answers: a bug in `musterd`, found by the test that
/// asks every operation.
async fn unrouted() -> ApiError {
    ApiError::internal("this operation has no handler")
}
