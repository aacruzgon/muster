//! Projects, repository mappings, subscriptions and agents. Roadmap task **S6** fills these
//! in; each is a stub until then.
//!
//! Until then each stub runs its operation's transaction, as S6 will (a read-only one for a
//! read, [`SurrealStore::write_once`] for a keyed write), with a body that refuses with
//! [`crate::NotImplemented`], so nothing is written.

use jiff::Timestamp;
use muster_core::{AgentId, Project, ProjectKey, ProjectName, RepoMatch, Subscription};

use crate::surreal::{SurrealStore, pending};
use crate::{AgentReport, PendingTask, Respond, StoreResult, WriteContext, Written};

/// [`crate::Store::projects`]. Stub until **S6**.
pub(crate) async fn projects(store: &SurrealStore) -> StoreResult<Vec<Project>> {
    store
        .read(|tx| async move { (tx, Err(pending(PendingTask::S6, "projects"))) })
        .await
}

/// [`crate::Store::project`]. Stub until **S6**.
pub(crate) async fn project(store: &SurrealStore, _key: &ProjectKey) -> StoreResult<Project> {
    store
        .read(|tx| async move { (tx, Err(pending(PendingTask::S6, "project"))) })
        .await
}

/// [`crate::Store::project_for_repo`]. Stub until **S6**.
pub(crate) async fn project_for_repo(
    store: &SurrealStore,
    _repo: &RepoMatch,
) -> StoreResult<Project> {
    store
        .read(|tx| async move { (tx, Err(pending(PendingTask::S6, "project_for_repo"))) })
        .await
}

/// [`crate::Store::create_project`]. Stub until **S6**.
pub(crate) async fn create_project(
    store: &SurrealStore,
    ctx: &WriteContext,
    _key: ProjectKey,
    _name: ProjectName,
    respond: Respond<'_, Project>,
) -> StoreResult<Written<Project>> {
    store
        .write_once(ctx, respond, |tx| async move {
            (tx, Err(pending(PendingTask::S6, "create_project")))
        })
        .await
}

/// [`crate::Store::map_repo`]. Stub until **S6**.
pub(crate) async fn map_repo(
    store: &SurrealStore,
    ctx: &WriteContext,
    _key: &ProjectKey,
    _repo: RepoMatch,
    respond: Respond<'_, Project>,
) -> StoreResult<Written<Project>> {
    store
        .write_once(ctx, respond, |tx| async move {
            (tx, Err(pending(PendingTask::S6, "map_repo")))
        })
        .await
}

/// [`crate::Store::subscribe`]. Stub until **S6**.
pub(crate) async fn subscribe(
    store: &SurrealStore,
    ctx: &WriteContext,
    _subscription: Subscription,
    respond: Respond<'_, Subscription>,
) -> StoreResult<Written<Subscription>> {
    store
        .write_once(ctx, respond, |tx| async move {
            (tx, Err(pending(PendingTask::S6, "subscribe")))
        })
        .await
}

/// [`crate::Store::unsubscribe`]. Stub until **S6**.
pub(crate) async fn unsubscribe(
    store: &SurrealStore,
    ctx: &WriteContext,
    _address: &AgentId,
    _project: Option<&ProjectKey>,
    respond: Respond<'_, ()>,
) -> StoreResult<Written<()>> {
    store
        .write_once(ctx, respond, |tx| async move {
            (tx, Err(pending(PendingTask::S6, "unsubscribe")))
        })
        .await
}

/// [`crate::Store::subscriptions`]. Stub until **S6**.
pub(crate) async fn subscriptions(
    store: &SurrealStore,
    _now: Timestamp,
) -> StoreResult<Vec<Subscription>> {
    store
        .read(|tx| async move { (tx, Err(pending(PendingTask::S6, "subscriptions"))) })
        .await
}

/// [`crate::Store::retire_agents`]. Stub until **S6**.
pub(crate) async fn retire_agents(
    store: &SurrealStore,
    _before: Timestamp,
) -> StoreResult<Vec<AgentId>> {
    store
        .write(|tx| async move { (tx, Err(pending(PendingTask::S6, "retire_agents"))) })
        .await
}

/// [`crate::Store::touch_agent`]. Stub until **S6**.
pub(crate) async fn touch_agent(
    store: &SurrealStore,
    _report: AgentReport<'_>,
    _now: Timestamp,
) -> StoreResult<()> {
    store
        .write(|tx| async move { (tx, Err(pending(PendingTask::S6, "touch_agent"))) })
        .await
}
