//! `GET /v1/agents` (`muster agents`): the agents Muster has recorded, with the tasks each
//! holds now (docs/cli-and-api.md, "The HTTP API"; GitHub #225).
//!
//! **Who may list whom:** any caller with a machine token lists every machine's agents, in
//! every peer-check mode. The trust boundary is the machine (docs/security.md), and every
//! machine already reads every task, its holder's id included; the list adds what each agent
//! reported about itself (kind, model, launcher, run) and when it was seen, and never a
//! token, a push target or an inbox.
//!
//! It is two reads, not one snapshot: the agents, then the tasks in progress. A claim made
//! between the two is shown on an agent already listed, since a claimer is recorded before
//! it claims.

use std::collections::BTreeMap;

use axum::extract::State;
use axum::response::Response;
use muster_api::{AgentList, AgentView};
use muster_core::{AgentId, Status, TaskId};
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
    json(&AgentList {
        agents: agents
            .iter()
            .map(|agent| AgentView::new(agent, claims.remove(&agent.id).unwrap_or_default()))
            .collect(),
    })
}
