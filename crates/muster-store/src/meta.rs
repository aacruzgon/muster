//! Projects, repository mappings, subscriptions and agents (roadmap **S6**).
//!
//! Reads run in [`SurrealStore::read`]. The keyed writes go through
//! [`SurrealStore::write_once`], which stores the idempotency record with them; `touch_agent`
//! and `retire_agents`, which carry no key, through [`SurrealStore::write`]. None of these
//! writes a task or an event, so none appears in the change feed.
//!
//! - **One project per repository** (docs/data-model.md, "A repository maps to one project").
//!   Two remotes are one by `muster_core::RepoRemote`'s `==`, and two paths by their machine
//!   and exact text. Both are [`RepoMatch`]'s own `==`, the only comparison here, so the rule
//!   is written once, in `muster-core`. `repos` is an array of objects that no unique index
//!   covers, and two `map_repo`s of one repository to two projects write two different project
//!   records, so each that adds a mapping also bumps `counter:repos`
//!   (docs/concurrency.md, "Write skew"): of two that overlap, one conflicts, and its retry
//!   sees the other's mapping.
//! - **A stored remote that isn't one** (written by hand, or kept from before a stricter rule)
//!   fails every call that returns its project with [`InvariantViolation::StoredRemote`]
//!   (exit 9), logged as [`BadMeta::Remote`], which names the project and the text. It can equal no remote, so lookups and mappings of other
//!   repositories go on past it, with a log line.
//! - **Clocks.** A project's `created_at` is the schema's `VALUE time::now()`, the database's
//!   clock. An agent's times are `musterd`'s: `touch_agent`'s `now`, and the time
//!   `retire_agents` runs.

use std::collections::BTreeSet;

use jiff::Timestamp;
use muster_core::{
    Agent, AgentId, AgentKind, InvariantViolation, Machine, NoticeKind, Project, ProjectKey,
    ProjectName, ProjectNameError, RemoteError, RepoMatch, RepoRemote, Subscription, TaskNumber,
};
use serde::{Deserialize, Serialize};
use surrealdb::types::{Array, Datetime, RecordId, Value};

use crate::surreal::{Fail, Param, Stmt, SurrealStore, Tx, from_datetime, to_datetime};
use crate::{
    AgentReport, AgentScope, Missing, Respond, StoreError, StoreResult, WriteContext, Written,
};

const ID: Param = Param::new("id");
const PROJECT: Param = Param::new("project");
const NAME: Param = Param::new("name");
const REPO: Param = Param::new("repo");
const AGENT: Param = Param::new("agent");
const NOTICES: Param = Param::new("notices");
const EXPIRES_AT: Param = Param::new("expires_at");
const NOW: Param = Param::new("now");
const KIND: Param = Param::new("kind");
const MODEL: Param = Param::new("model");
const LAUNCHER: Param = Param::new("launcher");
const RUN: Param = Param::new("run");
const ORCHESTRATOR: Param = Param::new("orchestrator");
const UNSEEN_SINCE: Param = Param::new("unseen_since");

// A project's key is its record id, projected as `key`.
const PROJECTS: &str = "SELECT *, record::id(id) AS key, \
    (IF roadmap != NONE THEN record::id(roadmap) END) AS roadmap_key FROM project ORDER BY id";
const ONE_PROJECT: &str = "SELECT *, record::id(id) AS key, \
    (IF roadmap != NONE THEN record::id(roadmap) END) AS roadmap_key FROM $id";
const EXISTS: &str = "SELECT VALUE id FROM $id";
// `next_number` starts at 1 and `repos` empty, the schema's defaults: the first task a create
// numbers from it is 1.
const CREATE_PROJECT: &str = "CREATE $id SET name = $name RETURN NONE";
const BUMP_REPOS: &str = "UPSERT counter:repos SET n += 1 RETURN NONE";
const ADD_REPO: &str = "UPDATE $id SET repos = array::append(repos, $repo) RETURN NONE";
// `UPSERT` writes the one record of an agent and project: every field is set, so a
// replacement keeps nothing of the old one.
const SUBSCRIBE: &str = "UPSERT $id SET agent = $agent, project = $project, \
    notices = $notices, expires_at = $expires_at RETURN NONE";
const ONE_SUBSCRIPTION: &str = "SELECT agent, \
    (IF project != NONE THEN record::id(project) END) AS project, notices, expires_at FROM $id";
const UNSUBSCRIBE: &str = "DELETE $id RETURN NONE";
const LIVE_SUBSCRIPTIONS: &str = "SELECT agent, \
    (IF project != NONE THEN record::id(project) END) AS project, notices, expires_at \
    FROM subscription WHERE expires_at = NONE OR expires_at > $now";
const LAST_SEEN: &str = "SELECT VALUE last_seen FROM ONLY $id";
const FIRST_SEEN: &str = "CREATE $id SET kind = $kind, model = $model, launcher = $launcher, \
    run = $run, orchestrator = $orchestrator, first_seen = $now, last_seen = $now RETURN NONE";
const SEEN_AGAIN: &str = "UPDATE $id SET kind = $kind, model = $model, launcher = $launcher, \
    run = $run, orchestrator = $orchestrator, last_seen = $now, retired_at = NONE RETURN NONE";
/// Every agent, or those not retired, in id order: `[machine, name]` sorts by machine, then name.
const AGENTS: &str = "SELECT record::id(id) AS key, kind, model, launcher, run, \
    orchestrator, first_seen, last_seen, retired_at FROM agent ORDER BY id";
const LIVE_AGENTS: &str = "SELECT record::id(id) AS key, kind, model, launcher, run, \
    orchestrator, first_seen, last_seen, retired_at FROM agent WHERE retired_at = NONE ORDER BY id";
const RETIRE: &str = "UPDATE agent SET retired_at = $now \
    WHERE retired_at = NONE AND last_seen < $unseen_since RETURN VALUE record::id(id)";

/// A stored record this module reads that doesn't decode, or holds what its type refuses: a
/// bug, reported loudly as the source of [`StoreError::Unavailable`].
#[derive(Debug, thiserror::Error)]
pub(crate) enum BadMeta {
    /// A project record whose fields don't fit their types.
    #[error("a stored project record doesn't decode")]
    Project(#[source] serde_json::Error),
    /// A project record whose id isn't a project key.
    #[error("a project record id that isn't a project key: {0:?}")]
    Key(String),
    /// A stored name that `ProjectName` refuses, such as one of only spaces, which the schema
    /// takes.
    #[error("project {project} stores a name no project can have")]
    Name {
        /// The project that stores it.
        project: ProjectKey,
        /// Why it was refused.
        #[source]
        source: ProjectNameError,
    },
    /// A stored remote that `RepoRemote` refuses.
    #[error("project {project} stores a remote that isn't a remote url: {url:?}")]
    Remote {
        /// The project that stores it.
        project: ProjectKey,
        /// The text stored.
        url: String,
        /// Why it isn't a remote.
        #[source]
        source: RemoteError,
    },
    /// A roadmap's root whose record id isn't a task's.
    #[error("project {0} stores a roadmap whose root isn't a task")]
    Roadmap(ProjectKey),
    /// A stored repository mapping that is neither a remote's nor a path's.
    #[error("project {project} stores a repository mapping that doesn't decode")]
    Repo {
        /// The project that stores it.
        project: ProjectKey,
        /// Why it was refused.
        #[source]
        source: serde_json::Error,
    },
    /// A subscription record whose fields don't fit their types.
    #[error("a stored subscription record doesn't decode")]
    Subscription(#[source] serde_json::Error),
    /// An agent record whose id isn't an agent's `[machine, name]`.
    #[error("an agent record id that isn't an agent's")]
    AgentKey(#[source] serde_json::Error),
    /// An agent record whose id holds a name no agent has.
    #[error("an agent record id that holds no agent's name")]
    AgentName(#[source] muster_core::IdError),
    /// An agent record whose fields don't fit their types.
    #[error("a stored agent record doesn't decode")]
    Agent(#[source] serde_json::Error),
    /// An agent whose `last_seen` is outside the range of an instant.
    #[error("an agent's last_seen is out of range")]
    LastSeen,
    /// A value that doesn't serialize.
    #[error("a value didn't encode")]
    Encode(#[source] serde_json::Error),
}

impl From<BadMeta> for Fail {
    /// A stored remote that isn't one is [`InvariantViolation::StoredRemote`], since every write
    /// parses its remote, logged with the project and the text it holds, which the variant can't
    /// carry; the rest is [`StoreError::Unavailable`].
    fn from(e: BadMeta) -> Self {
        if let BadMeta::Remote { source, .. } = &e {
            tracing::error!(error = %e, cause = %source, "a stored remote isn't one");
            return Self::Store(StoreError::Invariant(InvariantViolation::StoredRemote));
        }
        Self::Store(StoreError::Unavailable(Box::new(e)))
    }
}

/// A value as the database stores it: its wire form, which the schema's types hold.
fn wire<T: Serialize>(value: &T) -> Result<serde_json::Value, Fail> {
    serde_json::to_value(value).map_err(|e| BadMeta::Encode(e).into())
}

/// `project:<key>`.
pub(crate) fn project_record(key: &ProjectKey) -> RecordId {
    RecordId::new("project", key.as_str().to_owned())
}

fn missing_project(key: &ProjectKey) -> Fail {
    Fail::Store(StoreError::NotFound(Missing::Project(key.clone())))
}

/// A project that must exist: [`Missing::Project`] otherwise.
pub(crate) async fn known_project(tx: &Tx, key: &ProjectKey) -> Result<(), Fail> {
    let mut res = tx
        .run(Stmt::new(EXISTS).bind(ID, project_record(key)))
        .await?;
    let found: Vec<RecordId> = res.take(0)?;
    if found.is_empty() {
        return Err(missing_project(key));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Projects
// ---------------------------------------------------------------------------------------------

/// A project record as stored. Its name is checked only when the project is returned, so a bad
/// one in another project doesn't stop a lookup or a mapping.
#[derive(Debug, Deserialize)]
struct ProjectRow {
    key: String,
    name: String,
    repos: Vec<serde_json::Value>,
    next_number: TaskNumber,
    /// The root of its roadmap, as a task's record key.
    #[serde(default)]
    roadmap_key: Option<(String, u32)>,
    created_at: Timestamp,
}

/// One entry of a project's `repos`, as [`RepoMatch`] reads it.
fn stored_repo(project: &ProjectKey, entry: &serde_json::Value) -> Result<RepoMatch, BadMeta> {
    RepoMatch::deserialize(entry).map_err(|source| {
        let remote = (entry["by"] == "remote")
            .then(|| entry["url"].as_str())
            .flatten();
        match remote.map(|url| (url, RepoRemote::new(url))) {
            Some((url, Err(why))) => BadMeta::Remote {
                project: project.clone(),
                url: url.to_owned(),
                source: why,
            },
            _ => BadMeta::Repo {
                project: project.clone(),
                source,
            },
        }
    })
}

impl ProjectRow {
    fn key(&self) -> Result<ProjectKey, BadMeta> {
        ProjectKey::new(self.key.as_str()).map_err(|_| BadMeta::Key(self.key.clone()))
    }

    /// Whether the project maps `repo`, by [`RepoMatch`]'s `==`. An entry that doesn't decode
    /// can equal no repository: it is logged and passed over, so one bad entry can't stop the
    /// lookups and mappings of every other repository.
    fn maps(&self, key: &ProjectKey, repo: &RepoMatch) -> bool {
        self.repos
            .iter()
            .any(|entry| match stored_repo(key, entry) {
                Ok(stored) => stored == *repo,
                Err(e) => {
                    let cause = core::error::Error::source(&e).map(ToString::to_string);
                    tracing::error!(error = %e, ?cause, "a bad repository mapping; passed over");
                    false
                }
            })
    }

    /// The project, every field and mapping checked.
    fn project(self) -> Result<Project, BadMeta> {
        let key = self.key()?;
        let repos = self
            .repos
            .iter()
            .map(|entry| stored_repo(&key, entry))
            .collect::<Result<_, _>>()?;
        let name = ProjectName::new(self.name).map_err(|source| BadMeta::Name {
            project: key.clone(),
            source,
        })?;
        let roadmap = self
            .roadmap_key
            .map(crate::read::task_id)
            .transpose()
            .map_err(|_| BadMeta::Roadmap(key.clone()))?;
        Ok(Project {
            key,
            name,
            repos,
            next_number: self.next_number,
            roadmap,
            created_at: self.created_at,
        })
    }
}

/// The project rows statement 0 of `stmt` returns.
async fn project_rows(tx: &Tx, stmt: Stmt) -> Result<Vec<ProjectRow>, Fail> {
    let mut res = tx.run(stmt).await?;
    let rows: Vec<serde_json::Value> = res.take(0)?;
    rows.into_iter()
        .map(|row| serde_json::from_value(row).map_err(|e| BadMeta::Project(e).into()))
        .collect()
}

/// Project `key`, which must exist.
pub(crate) async fn load_project(tx: &Tx, key: &ProjectKey) -> Result<Project, Fail> {
    let row = project_rows(tx, Stmt::new(ONE_PROJECT).bind(ID, project_record(key)))
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| missing_project(key))?;
    Ok(row.project()?)
}

/// Every project in `tx`'s snapshot, in key order. One that doesn't decode fails the call.
pub(crate) async fn projects_in(tx: &Tx) -> Result<Vec<Project>, Fail> {
    project_rows(tx, Stmt::new(PROJECTS))
        .await?
        .into_iter()
        .map(|row| row.project().map_err(Fail::from))
        .collect()
}

/// [`crate::Store::projects`]: every project, in key order. One that doesn't decode fails the
/// call.
pub(crate) async fn projects(store: &SurrealStore) -> StoreResult<Vec<Project>> {
    store
        .read(|tx| async move {
            let result = projects_in(&tx).await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::project`].
pub(crate) async fn project(store: &SurrealStore, key: &ProjectKey) -> StoreResult<Project> {
    store
        .read(|tx| async move {
            let result = load_project(&tx, key).await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::project_for_repo`]: the project one of whose mappings equals `repo`.
pub(crate) async fn project_for_repo(
    store: &SurrealStore,
    repo: &RepoMatch,
) -> StoreResult<Project> {
    store
        .read(|tx| async move {
            let result = async {
                for row in project_rows(&tx, Stmt::new(PROJECTS)).await? {
                    if row.maps(&row.key()?, repo) {
                        return Ok(row.project()?);
                    }
                }
                Err(Fail::Store(StoreError::NotFound(Missing::RepoProject)))
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::create_project`]. Two creates of one key both write its record, so one
/// conflicts, and its retry answers [`StoreError::ProjectExists`].
pub(crate) async fn create_project(
    store: &SurrealStore,
    ctx: &WriteContext,
    key: ProjectKey,
    name: ProjectName,
    respond: Respond<'_, Project>,
) -> StoreResult<Written<Project>> {
    let (key, name) = (&key, &name);
    store
        .write_once(ctx, respond, |tx| async move {
            let result = insert_project(&tx, key, name).await;
            (tx, result)
        })
        .await
}

async fn insert_project(tx: &Tx, key: &ProjectKey, name: &ProjectName) -> Result<Project, Fail> {
    let record = project_record(key);
    let mut res = tx.run(Stmt::new(EXISTS).bind(ID, record.clone())).await?;
    let found: Vec<RecordId> = res.take(0)?;
    if !found.is_empty() {
        return Err(StoreError::ProjectExists(key.clone()).into());
    }
    tx.run(
        Stmt::new(CREATE_PROJECT)
            .bind(ID, record)
            .bind(NAME, name.as_str().to_owned()),
    )
    .await?;
    load_project(tx, key).await
}

/// [`crate::Store::map_repo`]: refused when another project maps the repository; nothing
/// changes when this one maps it already, in any spelling; otherwise the mapping is added as
/// given and `counter:repos` bumped, in the transaction that read every project's mappings.
pub(crate) async fn map_repo(
    store: &SurrealStore,
    ctx: &WriteContext,
    key: &ProjectKey,
    repo: RepoMatch,
    respond: Respond<'_, Project>,
) -> StoreResult<Written<Project>> {
    let repo = &repo;
    store
        .write_once(ctx, respond, |tx| async move {
            let result = add_repo(&tx, key, repo).await;
            (tx, result)
        })
        .await
}

async fn add_repo(tx: &Tx, key: &ProjectKey, repo: &RepoMatch) -> Result<Project, Fail> {
    let mut target = None;
    let mut holder = None;
    for row in project_rows(tx, Stmt::new(PROJECTS)).await? {
        let found = row.key()?;
        if found == *key {
            target = Some(row);
        } else if holder.is_none() && row.maps(&found, repo) {
            holder = Some(found);
        }
    }
    let target = target.ok_or_else(|| missing_project(key))?;
    if let Some(holder) = holder {
        return Err(StoreError::RepoMapped(holder).into());
    }
    let mut project = target.project()?;
    if !project.repos.contains(repo) {
        tx.run(Stmt::new(BUMP_REPOS)).await?;
        tx.run(
            Stmt::new(ADD_REPO)
                .bind(ID, project_record(key))
                .bind(REPO, wire(repo)?),
        )
        .await?;
        project.repos.push(repo.clone());
    }
    Ok(project)
}

// ---------------------------------------------------------------------------------------------
// Subscriptions
// ---------------------------------------------------------------------------------------------

/// `subscription:[agent, project:<key>]`, or `[agent, NONE]` for every project, so an
/// agent has one subscription per project (docs/data-model.md).
fn subscription_record(agent: &AgentId, project: Option<&ProjectKey>) -> RecordId {
    let project = project.map_or(Value::None, |p| Value::RecordId(project_record(p)));
    let key: Array = vec![Value::String(agent.to_string()), project].into();
    RecordId::new("subscription", key)
}

/// [`crate::Store::subscribe`]. A project that doesn't exist is [`Missing::Project`], as in
/// the in-memory store.
pub(crate) async fn subscribe(
    store: &SurrealStore,
    ctx: &WriteContext,
    subscription: Subscription,
    respond: Respond<'_, Subscription>,
) -> StoreResult<Written<Subscription>> {
    let wanted = &subscription;
    store
        .write_once(ctx, respond, |tx| async move {
            let result = put_subscription(&tx, wanted).await.map(|()| wanted.clone());
            (tx, result)
        })
        .await
}

/// Writes `wanted` over whatever its agent has for its project, which must exist.
async fn put_subscription(tx: &Tx, wanted: &Subscription) -> Result<(), Fail> {
    let project = wanted.project.as_ref();
    if let Some(project) = project {
        known_project(tx, project).await?;
    }
    let expires_at: Option<Datetime> = wanted.expires_at.map(to_datetime).transpose()?;
    tx.run(
        Stmt::new(SUBSCRIBE)
            .bind(ID, subscription_record(&wanted.agent, project))
            .bind(AGENT, wanted.agent.to_string())
            .bind(PROJECT, project.map(project_record))
            .bind(NOTICES, wire(&wanted.notices)?)
            .bind(EXPIRES_AT, expires_at),
    )
    .await?;
    Ok(())
}

/// [`crate::Store::extend_subscription`].
pub(crate) async fn extend_subscription(
    store: &SurrealStore,
    ctx: &WriteContext,
    project: Option<&ProjectKey>,
    notices: BTreeSet<NoticeKind>,
    respond: Respond<'_, Subscription>,
) -> StoreResult<Written<Subscription>> {
    let added = Subscription {
        agent: ctx.agent.clone(),
        project: project.cloned(),
        notices,
        expires_at: None,
    };
    let added = &added;
    store
        .write_once(ctx, respond, |tx| async move {
            let result = add_to_subscription(&tx, added, ctx.now).await;
            (tx, result)
        })
        .await
}

/// Adds `added` to the subscription its agent has for its project, and returns what that
/// leaves. It writes the record it read, so of two transactions that change it at once one
/// conflicts, and its retry reads what the other wrote.
async fn add_to_subscription(
    tx: &Tx,
    added: &Subscription,
    now: Timestamp,
) -> Result<Subscription, Fail> {
    let record = subscription_record(&added.agent, added.project.as_ref());
    let mut res = tx.run(Stmt::new(ONE_SUBSCRIPTION).bind(ID, record)).await?;
    let rows: Vec<serde_json::Value> = res.take(0)?;
    let current = rows
        .into_iter()
        .next()
        .map(stored_subscription)
        .transpose()?;
    let whole = added.clone().added_to(current, now);
    put_subscription(tx, &whole).await?;
    Ok(whole)
}

/// A subscription as [`ONE_SUBSCRIPTION`] and [`LIVE_SUBSCRIPTIONS`] read it.
fn stored_subscription(row: serde_json::Value) -> Result<Subscription, BadMeta> {
    serde_json::from_value(row).map_err(BadMeta::Subscription)
}

/// [`crate::Store::unsubscribe`]: removing a subscription that doesn't exist changes nothing,
/// as in the in-memory store.
pub(crate) async fn unsubscribe(
    store: &SurrealStore,
    ctx: &WriteContext,
    agent: &AgentId,
    project: Option<&ProjectKey>,
    respond: Respond<'_, ()>,
) -> StoreResult<Written<()>> {
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                let record = subscription_record(agent, project);
                tx.run(Stmt::new(UNSUBSCRIBE).bind(ID, record)).await?;
                Ok(())
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::subscriptions`]: those whose expiry, if any, is after `now`, ordered by
/// agent, then project, every-project first.
pub(crate) async fn subscriptions(
    store: &SurrealStore,
    now: Timestamp,
) -> StoreResult<Vec<Subscription>> {
    store
        .read(|tx| async move {
            let result = async {
                let mut res = tx
                    .run(Stmt::new(LIVE_SUBSCRIPTIONS).bind(NOW, to_datetime(now)?))
                    .await?;
                let rows: Vec<serde_json::Value> = res.take(0)?;
                let mut found = rows
                    .into_iter()
                    .map(stored_subscription)
                    .collect::<Result<Vec<_>, _>>()?;
                found.sort_by(|a, b| (&a.agent, &a.project).cmp(&(&b.agent, &b.project)));
                Ok(found)
            }
            .await;
            (tx, result)
        })
        .await
}

// ---------------------------------------------------------------------------------------------
// Agents
// ---------------------------------------------------------------------------------------------

/// `agent:[machine, name]`.
fn agent_record(id: &AgentId) -> RecordId {
    let key: Array = vec![
        Value::String(id.machine().to_string()),
        Value::String(id.name().to_owned()),
    ]
    .into();
    RecordId::new("agent", key)
}

/// An agent's id from its record key, `[machine, name]`.
fn agent_id(key: serde_json::Value) -> Result<AgentId, BadMeta> {
    let (machine, name): (Machine, String) =
        serde_json::from_value(key).map_err(BadMeta::AgentKey)?;
    AgentId::new(machine, name).map_err(BadMeta::AgentName)
}

/// An agent as [`AGENTS`] reads it.
#[derive(Deserialize)]
struct AgentRow {
    key: serde_json::Value,
    kind: AgentKind,
    model: Option<String>,
    launcher: Option<String>,
    run: Option<String>,
    orchestrator: Option<AgentId>,
    first_seen: Timestamp,
    last_seen: Timestamp,
    retired_at: Option<Timestamp>,
}

/// [`crate::Store::agents`]: one read of the `agent` table, in id order.
pub(crate) async fn agents(store: &SurrealStore, scope: AgentScope) -> StoreResult<Vec<Agent>> {
    let sql = match scope {
        AgentScope::NotRetired => LIVE_AGENTS,
        AgentScope::WithRetired => AGENTS,
    };
    store
        .read(|tx| async move {
            let result = async {
                let mut res = tx.run(Stmt::new(sql)).await?;
                let rows: Vec<serde_json::Value> = res.take(0)?;
                rows.into_iter()
                    .map(|row| {
                        let row: AgentRow = serde_json::from_value(row).map_err(BadMeta::Agent)?;
                        Ok(Agent {
                            id: agent_id(row.key)?,
                            kind: row.kind,
                            model: row.model,
                            launcher: row.launcher,
                            run: row.run,
                            orchestrator: row.orchestrator,
                            first_seen: row.first_seen,
                            last_seen: row.last_seen,
                            retired_at: row.retired_at,
                        })
                    })
                    .collect::<Result<Vec<_>, Fail>>()
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::retire_agents`]: marks retired, at this call's time on `musterd`'s clock,
/// every agent not yet retired and unseen since `before`, and returns their ids in order.
pub(crate) async fn retire_agents(
    store: &SurrealStore,
    before: Timestamp,
) -> StoreResult<Vec<AgentId>> {
    let now = Timestamp::now();
    store
        .write(|tx| async move {
            let result = async {
                let mut res = tx
                    .run(
                        Stmt::new(RETIRE)
                            .bind(NOW, to_datetime(now)?)
                            .bind(UNSEEN_SINCE, to_datetime(before)?),
                    )
                    .await?;
                let keys: Vec<serde_json::Value> = res.take(0)?;
                let mut retired = keys
                    .into_iter()
                    .map(agent_id)
                    .collect::<Result<Vec<_>, _>>()?;
                retired.sort();
                Ok(retired)
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::touch_agent`]: creates the agent on its first request; after that, writes
/// what it reports, and clears a retirement, only once [`Agent::LAST_SEEN_EVERY`] has passed
/// since `last_seen`. Two requests that write one agent at once conflict, and the retry finds
/// it fresh.
pub(crate) async fn touch_agent(
    store: &SurrealStore,
    report: AgentReport<'_>,
    now: Timestamp,
) -> StoreResult<()> {
    let report = &report;
    store
        .write(|tx| async move {
            let result = see(&tx, report, now).await;
            (tx, result)
        })
        .await
}

async fn see(tx: &Tx, report: &AgentReport<'_>, now: Timestamp) -> Result<(), Fail> {
    let record = agent_record(report.agent);
    let mut res = tx
        .run(Stmt::new(LAST_SEEN).bind(ID, record.clone()))
        .await?;
    let seen: Option<Datetime> = res.take(0)?;
    let write = match seen {
        None => FIRST_SEEN,
        Some(seen) => {
            let seen = from_datetime(&seen).ok_or(BadMeta::LastSeen)?;
            if now.duration_since(seen) < Agent::LAST_SEEN_EVERY {
                return Ok(());
            }
            SEEN_AGAIN
        }
    };
    tx.run(
        Stmt::new(write)
            .bind(ID, record)
            .bind(KIND, wire(&report.kind)?)
            .bind(MODEL, report.model.map(str::to_owned))
            .bind(LAUNCHER, report.launcher.map(str::to_owned))
            .bind(RUN, report.run.map(str::to_owned))
            .bind(ORCHESTRATOR, report.orchestrator.map(ToString::to_string))
            .bind(NOW, to_datetime(now)?),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    use tokio::sync::Barrier;

    use super::*;
    use crate::StoredResponse;
    use crate::surreal::tests::{answered, counter, ctx, migrated, raw};
    use crate::surreal::{ConnectOptions, Credentials};
    use crate::test_runtime::run;

    /// Runs `body` on `mem://` and on `surrealkv:`, production's engine.
    fn on_both_engines<F, Fut>(body: F)
    where
        F: Fn(SurrealStore) -> Fut + Send + Copy + 'static,
        Fut: Future<Output = ()>,
    {
        let dir = tempfile::tempdir().unwrap();
        let on_disk = format!("surrealkv://{}", dir.path().join("db").display());
        for endpoint in ["mem://".to_owned(), on_disk] {
            run(move || async move {
                let options = crate::surreal::tests::patient(ConnectOptions::new(
                    endpoint,
                    "muster",
                    "main",
                    Credentials::Unauthenticated,
                ));
                body(migrated(options).await).await;
            });
        }
    }

    /// Two writes whose first attempts both finish their reads and writes before either
    /// commits, so that they really overlap; a retry doesn't wait. Returns the two answers and
    /// how many attempts ran. A busy write is sent again under its own key ([`answered()`]), so
    /// both answers are the write's own; one that was stored all the same is replayed, and fails
    /// the test.
    async fn overlapping<T, F>(store: &SurrealStore, body: F) -> ([StoreResult<T>; 2], u32)
    where
        F: AsyncFn(&Tx, usize) -> Result<T, Fail>,
    {
        static CALLS: AtomicU32 = AtomicU32::new(0);
        let call = CALLS.fetch_add(1, Ordering::SeqCst);
        let gate = Barrier::new(2);
        let attempts = AtomicU32::new(0);
        let (gate, attempts, body) = (&gate, &attempts, &body);
        let one = |writer: usize| async move {
            let key = format!("overlapping-{call}-{writer}");
            let ctx = &ctx("mac:racer", &key, 0, Timestamp::now());
            let respond = &|_: &T| StoredResponse {
                status: 200,
                content_type: "application/json".to_owned(),
                body: Vec::new(),
            };
            let waited = AtomicBool::new(false);
            let waited = &waited;
            let answer = answered(|| {
                store.write_once(ctx, respond, |tx| async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    let result = body(&tx, writer).await;
                    if !waited.swap(true, Ordering::SeqCst) {
                        gate.wait().await;
                    }
                    (tx, result)
                })
            });
            answer.await.map(|written| match written {
                Written::Fresh(value) => value,
                Written::Replayed(_) => {
                    panic!("writer {writer} was answered busy, but its write was stored")
                }
            })
        };
        let (a, b) = tokio::join!(one(0), one(1));
        ([a, b], attempts.load(Ordering::SeqCst))
    }

    fn remote(url: &str) -> RepoMatch {
        RepoMatch::Remote {
            url: url.parse().unwrap(),
        }
    }

    async fn two_projects(store: &SurrealStore) -> [ProjectKey; 2] {
        raw(store)
            .run(Stmt::new(
                "CREATE project:aaa SET name = 'a'; CREATE project:bbb SET name = 'b';",
            ))
            .await
            .unwrap();
        ["aaa".parse().unwrap(), "bbb".parse().unwrap()]
    }

    async fn mappings(store: &SurrealStore) -> usize {
        let all = projects(store).await.unwrap();
        all.iter().map(|p| p.repos.len()).sum()
    }

    /// Two spellings of one remote mapped to two projects at once: both read every project's
    /// mappings before either commits, so only the bump of `counter:repos` makes them
    /// conflict. One commits; the other's retry is refused, naming the winner.
    #[test]
    fn overlapping_mappings_of_one_remote_leave_one() {
        on_both_engines(|store| async move {
            let keys = two_projects(&store).await;
            let spellings = [
                remote("git@github.com:org/repo.git"),
                remote("https://github.com/Org/Repo"),
            ];
            let (keys_ref, spellings) = (&keys, &spellings);
            let (answers, attempts) = overlapping(&store, async |tx, w| {
                add_repo(tx, &keys_ref[w], &spellings[w]).await
            })
            .await;
            // Both reached their commits, and one of them ran again: once, or more when its
            // retry met the winner's commit still landing, on a loaded machine.
            assert!(attempts >= 3, "{attempts}: {answers:?}");
            let [a, b] = answers;
            let (winner, loser) = match (a, b) {
                (Ok(p), Err(e)) | (Err(e), Ok(p)) => (p, e),
                other => panic!("not one winner: {other:?}"),
            };
            assert!(
                matches!(&loser, StoreError::RepoMapped(k) if *k == winner.key),
                "{loser:?}"
            );
            assert_eq!(mappings(&store).await, 1);
            assert_eq!(
                counter(&raw(&store), "SELECT VALUE n FROM ONLY counter:repos").await,
                1
            );
        });
    }

    /// The control: the same race without the bump commits both, which is the write skew the
    /// counter exists for, so the test above can't pass by the two never overlapping.
    #[test]
    fn without_the_counter_overlapping_mappings_both_commit() {
        on_both_engines(|store| async move {
            let keys = two_projects(&store).await;
            let repo = remote("github.com/org/repo");
            let (keys_ref, repo) = (&keys, &repo);
            let (answers, attempts) = overlapping(&store, async |tx, w| {
                // `add_repo`'s reads and its write, without `BUMP_REPOS`.
                let rows = project_rows(tx, Stmt::new(PROJECTS)).await?;
                for row in rows {
                    assert!(!row.maps(&row.key()?, repo), "read before either committed");
                }
                tx.run(
                    Stmt::new(ADD_REPO)
                        .bind(ID, project_record(&keys_ref[w]))
                        .bind(REPO, wire(repo)?),
                )
                .await?;
                Ok(())
            })
            .await;
            assert_eq!(attempts, 2, "{answers:?}");
            assert!(answers.iter().all(Result::is_ok), "{answers:?}");
            assert_eq!(mappings(&store).await, 2, "one repository in two projects");
        });
    }

    /// `mac:orch`'s subscription to `project:aaa`, for `notices`.
    fn watching(notices: &[NoticeKind]) -> Subscription {
        Subscription {
            agent: "mac:orch".parse().unwrap(),
            project: Some("aaa".parse().unwrap()),
            notices: notices.iter().copied().collect(),
            expires_at: None,
        }
    }

    /// Two adds to one subscription, each reading it before either commits: one commits, the
    /// other's retry reads what it wrote, and both kinds are kept, whether the agent had a
    /// subscription or not.
    #[test]
    fn overlapping_adds_to_a_subscription_are_both_kept() {
        on_both_engines(|store| async move {
            two_projects(&store).await;
            let kinds = [NoticeKind::Ready, NoticeKind::Step];
            for had in [None, Some(NoticeKind::Health)] {
                raw(&store)
                    .run(Stmt::new("DELETE subscription"))
                    .await
                    .unwrap();
                if let Some(had) = had {
                    let had = &watching(&[had]);
                    store
                        .write(|tx| async move {
                            let result = put_subscription(&tx, had).await;
                            (tx, result)
                        })
                        .await
                        .unwrap();
                }
                let now = Timestamp::now();
                let (answers, attempts) = overlapping(&store, async |tx, w| {
                    add_to_subscription(tx, &watching(&[kinds[w]]), now).await
                })
                .await;
                assert!(attempts >= 3, "{attempts}: {answers:?}");
                let all: Vec<NoticeKind> = kinds.into_iter().chain(had).collect();
                assert_eq!(
                    subscriptions(&store, now).await.unwrap(),
                    [watching(&all)],
                    "{answers:?}"
                );
                // The one that went second answers with both.
                assert!(answers.iter().all(Result::is_ok), "{answers:?}");
                assert!(
                    answers.iter().flatten().any(|s| *s == watching(&all)),
                    "{answers:?}"
                );
            }
        });
    }

    /// The control: reading in one transaction and writing the union in another, as
    /// `rex-agent spawn` did (#217), loses one of two adds that both read first.
    #[test]
    fn a_read_then_a_write_of_the_union_loses_an_add() {
        on_both_engines(|store| async move {
            two_projects(&store).await;
            let now = Timestamp::now();
            for kind in [NoticeKind::Ready, NoticeKind::Step] {
                // Each read what was there before the other wrote: nothing.
                let whole = &watching(&[kind]).added_to(None, now);
                store
                    .write(|tx| async move {
                        let result = put_subscription(&tx, whole).await;
                        (tx, result)
                    })
                    .await
                    .unwrap();
            }
            assert_eq!(
                subscriptions(&store, now).await.unwrap(),
                [watching(&[NoticeKind::Step])]
            );
        });
    }

    /// An add and a replacement of one subscription at once leave what one order of the two
    /// would: the replacement alone, or with the added kind; never a kind of the one replaced.
    #[test]
    fn an_add_overlapping_a_replacement_leaves_one_order_of_the_two() {
        on_both_engines(|store| async move {
            two_projects(&store).await;
            let before = &watching(&[NoticeKind::Health]);
            store
                .write(|tx| async move {
                    let result = put_subscription(&tx, before).await;
                    (tx, result)
                })
                .await
                .unwrap();
            let now = Timestamp::now();
            let replacement = watching(&[NoticeKind::Closed]);
            let (answers, attempts) = overlapping(&store, async |tx, w| {
                if w == 0 {
                    add_to_subscription(tx, &watching(&[NoticeKind::Ready]), now).await
                } else {
                    put_subscription(tx, &replacement).await?;
                    Ok(replacement.clone())
                }
            })
            .await;
            assert!(attempts >= 3, "{attempts}: {answers:?}");
            let left = subscriptions(&store, now).await.unwrap();
            let [Ok(added), Ok(_)] = answers else {
                panic!("one was refused: {answers:?}");
            };
            let add_first = added == watching(&[NoticeKind::Health, NoticeKind::Ready])
                && left == [replacement];
            let add_second = added == watching(&[NoticeKind::Closed, NoticeKind::Ready])
                && left == [added.clone()];
            assert!(add_first || add_second, "answered {added:?}, left {left:?}");
        });
    }

    /// Two creates of one key, both past the existence check before either commits: one
    /// commits, and the other's retry finds the project.
    #[test]
    fn overlapping_creates_of_one_project_leave_one() {
        on_both_engines(|store| async move {
            let key: ProjectKey = "uwb".parse().unwrap();
            let names = [
                ProjectName::new("first").unwrap(),
                ProjectName::new("second").unwrap(),
            ];
            let (key_ref, names) = (&key, &names);
            let (answers, attempts) = overlapping(&store, async |tx, w| {
                insert_project(tx, key_ref, &names[w]).await
            })
            .await;
            assert!(attempts >= 3, "{attempts}: {answers:?}");
            let [a, b] = answers;
            let (winner, loser) = match (a, b) {
                (Ok(p), Err(e)) | (Err(e), Ok(p)) => (p, e),
                other => panic!("not one winner: {other:?}"),
            };
            assert!(
                matches!(&loser, StoreError::ProjectExists(k) if *k == key),
                "{loser:?}"
            );
            assert_eq!(projects(&store).await.unwrap(), [winner]);
        });
    }
}
