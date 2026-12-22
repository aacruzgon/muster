//! `GET /v1/agents` (`muster agents`): the agents Muster has recorded, with the tasks each
//! holds now and the projects each watches (docs/cli-and-api.md, "The HTTP API"; GitHub #225,
//! #573).
//!
//! **Who may list whom:** any caller with a machine token lists every machine's agents, in
//! every peer-check mode. The trust boundary is the machine (docs/security.md), and every
//! machine already reads every task, its holder's id included; the list adds what each agent
//! reported about itself (kind, model, launcher, run) and when it was seen, and never a
//! token, a push target or an inbox. Of an agent's subscriptions it adds only the projects
//! they name (`watching`, `watching_every_project`): never their notice kinds or when they
//! lapse.
//!
//! **What an agent watches:** its live subscriptions that name a task (any notice kind but
//! `health`: `NoticeKind::names_a_task`). A subscription to `health` alone says nothing of
//! a project, so it adds neither a key to `watching` nor `true` to `watching_every_project`.
//! Every listed agent gets both fields, `[]` and `false` when it watches nothing; a
//! subscription of an agent not listed (a retired one, without `retired=true`) is not read
//! into any answer.
//!
//! It is three reads, not one snapshot: the agents, then the tasks in progress, then the live
//! subscriptions. The answer lists the agents of the first read only. An agent first recorded
//! after that read is missing from this answer, with its claim and subscription, until the next
//! read; a subscription of an agent the first read did not see is dropped, so it makes no
//! phantom entry.

use std::collections::{BTreeMap, BTreeSet};

use axum::extract::State;
use axum::response::Response;
use muster_api::{AgentList, AgentView};
use muster_core::{AgentId, ProjectKey, Status, TaskId};
use muster_store::{AgentScope, Store, TaskFilter};

use super::support::{Query, Seen, json};
use crate::AppState;
use crate::error::ApiResult;

/// `GET /v1/agents`: those not retired, or with `retired=true` every one, in id order.
pub(super) async fn list<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    mut query: Query,
) -> ApiResult<Response> {
    let scope = if query.flag("retired")? {
        AgentScope::WithRetired
    } else {
        AgentScope::NotRetired
    };
    query.finish()?;
    let agents = state.store().agents(scope).await?;
    let held = state
        .store()
        .tasks(&TaskFilter {
            statuses: [Status::InProgress].into(),
            ..TaskFilter::default()
        })
        .await?;
    // The store lists tasks in id order, so each agent's claims are too.
    let mut claims: BTreeMap<AgentId, Vec<TaskId>> = BTreeMap::new();
    for task in &held {
        if let Some(claim) = task.claim() {
            claims
                .entry(claim.agent.clone())
                .or_default()
                .push(task.id.clone());
        }
    }
    let subscriptions = state.store().subscriptions(state.now()).await?;
    let mut watching: BTreeMap<AgentId, Watching> = BTreeMap::new();
    for subscription in &subscriptions {
        if !subscription.notices.iter().any(|kind| kind.names_a_task()) {
            continue;
        }
        let entry = watching.entry(subscription.agent.clone()).or_default();
        match &subscription.project {
            Some(project) => {
                entry.projects.insert(project.clone());
            }
            None => entry.every = true,
        }
    }
    json(&AgentList {
        agents: agents
            .iter()
            .map(|agent| {
                let mine = watching.remove(&agent.id).unwrap_or_default();
                AgentView::new(agent, claims.remove(&agent.id).unwrap_or_default())
                    .with_watching(mine.projects, mine.every)
            })
            .collect(),
    })
}

/// What one agent watches, from its live subscriptions that name a task: the projects it
/// names, and whether one of them is for every project.
#[derive(Default)]
struct Watching {
    projects: BTreeSet<ProjectKey>,
    every: bool,
}
