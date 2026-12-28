//! What every handler shares: the extractors that turn a request into typed input or a
//! problem, the request hash behind idempotent writes, and the helpers that turn a store's
//! answer into a response.
//!
//! No extractor here uses axum's own rejections, which are plain text: every refusal is a
//! problem with an exit code (docs/cli-and-api.md, "Output and exit codes"), because an
//! agent parses it.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::LazyLock;

use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, FromRequestParts, MatchedPath, RawPathParams, Request, State};
use axum::http::header::{self, HeaderMap, HeaderValue};
use axum::http::request::Parts;
use axum::http::{Method, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::Response;
use http_body_util::{BodyExt as _, LengthLimitError, Limited};
use jiff::Timestamp;
use muster_api::{HEADER_IDEMPOTENCY_KEY, Method as ApiMethod, OPERATIONS, PROBLEM_JSON};
use muster_core::{Agent, AgentId, AgentKind, ExitCode, IdempotencyKey, Link, LinkKind, TaskId};
use muster_store::{AgentReport, RequestHash, Store, StoredResponse, WriteContext, Written};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::auth::Caller;
use crate::compression::{self, Coding};
use crate::error::{ApiError, ApiResult};
use crate::{AppState, ClockState};

/// The largest request body a write may carry, once decompressed.
pub(super) const MAX_BODY: usize = 4 << 20;

/// What a refused request says when a request that passed authentication has no agent. The
/// authentication layer requires the header on every `/v1` request, so this is a bug.
const NO_AGENT: &str = "a /v1 request reached a handler without an agent";

/// A refusal of the request as bad input (exit 1), saying why.
pub(super) fn bad_input(detail: impl Into<String>) -> ApiError {
    ApiError::new(ExitCode::BadInput, detail)
}

/// The text of a serde error, without its position, which means nothing to a client.
fn why(e: &serde_json::Error) -> String {
    e.to_string()
}

// ---- Who is asking ------------------------------------------------------------------

/// Proof that the agent was recorded: every handler takes it first, so an agent that only
/// reads is still seen, unless the read is passive (`Muster-Agent-Passive`, which the
/// authentication layer accepts only on a `GET`) (`touch_agent`: its first request records it, and a request refreshes
/// `last_seen` at most every minute). A bookkeeping failure never fails the request: the
/// read or write that follows meets the same database and reports it.
#[derive(Debug, Clone)]
pub(super) struct Seen(pub(super) muster_core::AgentId);

impl<S: Store + 'static> FromRequestParts<AppState<S>> for Seen {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState<S>) -> Result<Self, ApiError> {
        let caller =
            parts.extensions.get::<Caller>().cloned().ok_or_else(|| {
                ApiError::internal("a /v1 request reached a handler unauthenticated")
            })?;
        let agent = caller
            .agent
            .as_ref()
            .ok_or_else(|| ApiError::internal(NO_AGENT))?;
        // A passive read (`Muster-Agent-Passive`, only ever on a GET) leaves the agent as
        // it was. Recording an agent is a write: while the clock is behind the change feed,
        // like every write, it waits.
        if caller.passive || state.vitals().clock() == ClockState::BehindFeed {
            return Ok(Self(agent.clone()));
        }
        let report = AgentReport {
            agent,
            kind: caller.kind.unwrap_or_else(|| kind_when_none_sent(agent)),
            model: caller.model.as_deref(),
            launcher: caller.launcher.as_deref(),
            run: caller.run.as_deref(),
            orchestrator: caller.orchestrator.as_ref(),
        };
        if let Err(error) = state.store().touch_agent(report, state.now()).await {
            tracing::warn!(%agent, %error, "couldn't record the agent");
        }
        Ok(Self(agent.clone()))
    }
}

/// The kind of an agent that sends none (docs/cli-and-api.md, "The HTTP API"): the unnamed
/// agent at a terminal, `<machine>:human`, is a person; any other agent is `other`.
fn kind_when_none_sent(agent: &AgentId) -> AgentKind {
    if agent.name() == Agent::HUMAN {
        AgentKind::Human
    } else {
        AgentKind::Other
    }
}

// ---- Parameters ---------------------------------------------------------------------

/// Reject parameters absent from the operation's OpenAPI declaration, before calling
/// the handler. Routes with no declared query parameters accept none.
pub(crate) async fn validate_query<S: Store + 'static>(
    State(state): State<AppState<S>>,
    path: MatchedPath,
    mut request: Request,
    next: Next,
) -> ApiResult<Response> {
    if request.uri().query().is_some_and(|raw| !raw.is_empty()) {
        let declared = declared_query(path.as_str(), request.method());
        let allowed = declared.map_or(&[][..], |query| query.names.as_slice());
        let query = Query::from_uri(request.uri()).and_then(|query| {
            query.check_names(|name| allowed.iter().any(|param| param == name))?;
            Ok(query)
        });
        match query {
            Ok(query) => {
                request.extensions_mut().insert(query);
            }
            Err(error) => {
                // Record the agent as the handler's Seen extractor would have.
                if declared.is_some_and(|query| !super::SERVED_ELSEWHERE.contains(&query.id)) {
                    let (mut parts, _) = request.into_parts();
                    Seen::from_request_parts(&mut parts, &state).await?;
                }
                return Err(error);
            }
        }
    }
    Ok(next.run(request).await)
}

struct DeclaredQuery {
    id: &'static str,
    path: &'static str,
    method: ApiMethod,
    names: Vec<String>,
}

fn declared_query(path: &str, method: &Method) -> Option<&'static DeclaredQuery> {
    static DECLARED: LazyLock<Vec<DeclaredQuery>> = LazyLock::new(|| {
        OPERATIONS
            .iter()
            .map(|op| DeclaredQuery {
                id: op.id,
                path: op.path,
                method: op.method,
                names: op.query_parameters().into_iter().map(|p| p.name).collect(),
            })
            .collect()
    });

    let path = path.strip_prefix("/v1")?;
    let method = match *method {
        Method::GET | Method::HEAD => ApiMethod::Get,
        Method::POST => ApiMethod::Post,
        Method::PATCH => ApiMethod::Patch,
        Method::DELETE => ApiMethod::Delete,
        _ => return None,
    };
    DECLARED
        .iter()
        .find(|query| query.path == path && query.method == method)
}

/// A request's query string, read parameter by parameter. [`validate_query`] refuses
/// undeclared names. [`Query::finish`] also refuses declared parameters the handler
/// hasn't read.
#[derive(Clone, Debug)]
pub(super) struct Query {
    pairs: Vec<(String, String)>,
    used: BTreeSet<&'static str>,
}

impl<S: Send + Sync> FromRequestParts<S> for Query {
    type Rejection = ApiError;

    fn from_request_parts(
        parts: &mut Parts,
        _: &S,
    ) -> impl Future<Output = Result<Self, ApiError>> + Send {
        std::future::ready(
            parts
                .extensions
                .remove::<Self>()
                .map_or_else(|| Self::from_uri(&parts.uri), Ok),
        )
    }
}

/// A text as the type that reads it from a JSON string, such as an id or an enum.
fn from_text<T: DeserializeOwned>(name: &str, text: &str) -> ApiResult<T> {
    serde_json::from_value(Value::String(text.to_owned()))
        .map_err(|e| bad_input(format!("{name}: {}", why(&e))))
}

impl Query {
    fn from_uri(uri: &Uri) -> ApiResult<Self> {
        axum::extract::Query::<Vec<(String, String)>>::try_from_uri(uri)
            .map(|axum::extract::Query(pairs)| Self {
                pairs,
                used: BTreeSet::new(),
            })
            .map_err(|_| bad_input("the query string isn't valid"))
    }

    /// The values of `name`, in the order given.
    fn values(&mut self, name: &'static str) -> Vec<&str> {
        self.used.insert(name);
        self.pairs
            .iter()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .collect()
    }

    /// A parameter given at most once, read as `T` from its text.
    pub(super) fn one<T: DeserializeOwned>(&mut self, name: &'static str) -> ApiResult<Option<T>> {
        match self.values(name)[..] {
            [] => Ok(None),
            [text] => from_text(name, text).map(Some),
            _ => Err(bad_input(format!("{name} is given more than once"))),
        }
    }

    /// A parameter given any number of times.
    pub(super) fn all<T: DeserializeOwned>(&mut self, name: &'static str) -> ApiResult<Vec<T>> {
        self.values(name)
            .into_iter()
            .map(|text| from_text(name, text))
            .collect()
    }

    /// A count, given at most once, from 1.
    pub(super) fn count(&mut self, name: &'static str) -> ApiResult<Option<core::num::NonZeroU32>> {
        match self.values(name)[..] {
            [] => Ok(None),
            [text] => text
                .parse()
                .map(Some)
                .map_err(|_| bad_input(format!("{name} isn't a whole number from 1"))),
            _ => Err(bad_input(format!("{name} is given more than once"))),
        }
    }

    /// A parameter's raw text, given at most once, for a type with its own text form.
    pub(super) fn values_of(&mut self, name: &'static str) -> ApiResult<Option<String>> {
        match self.values(name)[..] {
            [] => Ok(None),
            [text] => Ok(Some(text.to_owned())),
            _ => Err(bad_input(format!("{name} is given more than once"))),
        }
    }

    /// A whole number from 0, given at most once, such as a notice number: read as a
    /// number, not as the JSON string [`Query::one`] reads.
    pub(super) fn number(&mut self, name: &'static str) -> ApiResult<Option<u64>> {
        match self.values(name)[..] {
            [] => Ok(None),
            [text] if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) => text
                .parse()
                .map(Some)
                .map_err(|_| bad_input(format!("{name} is too large"))),
            [_] => Err(bad_input(format!("{name} isn't a whole number from 0"))),
            _ => Err(bad_input(format!("{name} is given more than once"))),
        }
    }

    /// A flag: `true` or `false`, at most once; false when absent.
    pub(super) fn flag(&mut self, name: &'static str) -> ApiResult<bool> {
        match self.values(name)[..] {
            ["true"] => Ok(true),
            [] | ["false"] => Ok(false),
            [_] => Err(bad_input(format!("{name} is true or false"))),
            _ => Err(bad_input(format!("{name} is given more than once"))),
        }
    }

    /// Ends the reading.
    ///
    /// # Errors
    /// When the request has a parameter no one read.
    pub(super) fn finish(self) -> ApiResult<()> {
        self.check_names(|name| self.used.contains(name))
    }

    fn check_names(&self, allowed: impl Fn(&str) -> bool) -> ApiResult<()> {
        match self.pairs.iter().find(|(key, _)| !allowed(key)) {
            Some((key, _)) => Err(bad_input(format!("unknown query parameter {key}"))),
            None => Ok(()),
        }
    }
}

/// The value of path parameter `name`, read as `T`. A route without it is a bug in the
/// router, not in the request.
fn path_param<T: DeserializeOwned>(parts: &RawPathParams, name: &str) -> ApiResult<T> {
    let (_, value) = parts
        .iter()
        .find(|(key, _)| *key == name)
        .ok_or_else(|| ApiError::internal(format!("the route has no {name} parameter")))?;
    from_text(name, value)
}

async fn raw_params<S: Send + Sync>(parts: &mut Parts, state: &S) -> ApiResult<RawPathParams> {
    RawPathParams::from_request_parts(parts, state)
        .await
        .map_err(|_| ApiError::internal("the route's path parameters couldn't be read"))
}

/// `{id}`: a task id.
#[derive(Debug, Clone)]
pub(super) struct TaskPath(pub(super) TaskId);

impl<S: Send + Sync> FromRequestParts<S> for TaskPath {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        let raw = raw_params(parts, state).await?;
        path_param(&raw, "id").map(Self)
    }
}

/// `{key}`: a project key.
#[derive(Debug, Clone)]
pub(super) struct ProjectPath(pub(super) muster_core::ProjectKey);

impl<S: Send + Sync> FromRequestParts<S> for ProjectPath {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        let raw = raw_params(parts, state).await?;
        path_param(&raw, "key").map(Self)
    }
}

/// `{id}/links/{kind}/{to}`: the edge from the task in the path.
#[derive(Debug, Clone)]
pub(super) struct LinkPath(pub(super) Link);

impl<S: Send + Sync> FromRequestParts<S> for LinkPath {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        let raw = raw_params(parts, state).await?;
        let from: TaskId = path_param(&raw, "id")?;
        let kind: LinkKind = path_param(&raw, "kind")?;
        let to: TaskId = path_param(&raw, "to")?;
        Link::new(kind, from, to)
            .map(Self)
            .map_err(|e| bad_input(e.to_string()))
    }
}

/// `{id}` and `{step}`: a task's run and one of its steps, by name.
#[derive(Debug, Clone)]
pub(super) struct StepPath(pub(super) TaskId, pub(super) String);

impl<S: Send + Sync> FromRequestParts<S> for StepPath {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        let raw = raw_params(parts, state).await?;
        Ok(Self(path_param(&raw, "id")?, path_param(&raw, "step")?))
    }
}

/// `{key}` and `{name}`: a project's procedure.
#[derive(Debug, Clone)]
pub(super) struct ProcedurePath(pub(super) muster_core::ProjectKey, pub(super) String);

impl<S: Send + Sync> FromRequestParts<S> for ProcedurePath {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        let raw = raw_params(parts, state).await?;
        Ok(Self(path_param(&raw, "key")?, path_param(&raw, "name")?))
    }
}

/// `{id}` and `{n}`: a task's decision, by its number.
#[derive(Debug, Clone)]
pub(super) struct DecisionPath(pub(super) TaskId, pub(super) core::num::NonZeroU32);

impl<S: Send + Sync> FromRequestParts<S> for DecisionPath {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        let raw = raw_params(parts, state).await?;
        let n: String = path_param(&raw, "n")?;
        let n = n
            .parse()
            .map_err(|_| bad_input("n isn't a whole number from 1"))?;
        Ok(Self(path_param(&raw, "id")?, n))
    }
}

/// The launcher the caller names, if it names one.
#[derive(Debug, Clone)]
pub(super) struct Launcher(pub(super) Option<String>);

impl<S: Send + Sync> FromRequestParts<S> for Launcher {
    type Rejection = ApiError;
    fn from_request_parts(
        parts: &mut Parts,
        _: &S,
    ) -> impl Future<Output = Result<Self, ApiError>> + Send {
        let caller = parts.extensions.get::<Caller>();
        std::future::ready(Ok(Self(caller.and_then(|c| c.launcher.clone()))))
    }
}

// ---- Writes -------------------------------------------------------------------------

/// The body of a write that takes none: nothing, or `{}`. A field is refused, as
/// `deny_unknown_fields` refuses one in a real body, so a caller who sends `force` to
/// `unblock` learns it doesn't count.
#[derive(Debug, Clone, Copy)]
pub(super) struct NoBody;

impl<'de> serde::Deserialize<'de> for NoBody {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Empty;
        impl<'de> serde::de::Visitor<'de> for Empty {
            type Value = NoBody;
            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("no body, or an empty object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<NoBody, A::Error> {
                match map.next_key::<String>()? {
                    None => Ok(NoBody),
                    Some(key) => Err(serde::de::Error::custom(format!(
                        "this write takes no body, and {key} isn't a field"
                    ))),
                }
            }
        }
        d.deserialize_map(Empty)
    }
}

impl Serialize for NoBody {
    /// `{}`, for the request hash: every body these writes take means the same thing.
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;
        s.serialize_map(Some(0))?.end()
    }
}

/// A write, ready for the store: who made it, the key and hash that make it safe to retry,
/// and its body, parsed.
///
/// The agent is the caller's, taken from the authenticated `Muster-Agent` header: the event
/// actor and machine are never read from the body. An empty body is `{}`, so a claim that
/// asks for the default lease needn't send one.
#[derive(Debug)]
pub(super) struct Write<B> {
    /// What the store needs of the request.
    pub(super) ctx: WriteContext,
    /// The body.
    pub(super) body: B,
}

impl<S, B> FromRequest<AppState<S>> for Write<B>
where
    S: Store + 'static,
    B: DeserializeOwned + Serialize + Send,
{
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &AppState<S>) -> Result<Self, ApiError> {
        let unread = Unread::new(request, state)?;
        let (head, bytes) = state.writes().read(unread).await?;
        let (body, typed) = typed(parse_body(&bytes)?)?;
        let ctx = head.context(&typed, state.now());
        Ok(Self { ctx, body })
    }
}

/// A write that may be made, whose body is still with its client.
#[derive(Debug)]
pub(super) struct Unread {
    pub(super) head: Head,
    pub(super) body: Body,
}

/// All of a write but its body.
#[derive(Debug)]
pub(super) struct Head {
    pub(super) parts: Parts,
    agent: AgentId,
    idempotency: IdempotencyKey,
}

impl Unread {
    /// # Errors
    /// Busy while the clock guard refuses writes, and bad input for a missing or bad
    /// idempotency key.
    pub(super) fn new<S: Store + 'static>(
        request: Request,
        state: &AppState<S>,
    ) -> ApiResult<Self> {
        // The clock guard (docs/concurrency.md, "Commit order, visibility and the clock"):
        // while the clock is behind the change feed, no write is accepted.
        if state.vitals().clock() == ClockState::BehindFeed {
            return Err(ApiError::new(
                ExitCode::Busy,
                "the clock is behind the change feed; writes are refused",
            ));
        }
        let (parts, body) = request.into_parts();
        let agent = parts
            .extensions
            .get::<Caller>()
            .and_then(|caller| caller.agent.clone())
            .ok_or_else(|| ApiError::internal(NO_AGENT))?;
        let idempotency = idempotency_key(&parts.headers)?;
        let head = Head {
            parts,
            agent,
            idempotency,
        };
        Ok(Self { head, body })
    }

    /// The body, of at most `limit` bytes ([`read_body`]).
    pub(super) async fn read(self, limit: usize) -> ApiResult<(Head, Bytes)> {
        let bytes = read_body(&self.head.parts.headers, self.body, limit).await?;
        Ok((self.head, bytes))
    }

    /// The body, dropped ([`discard`]).
    pub(super) async fn discard(self, limit: usize) {
        discard(self.body, limit).await;
    }
}

/// Takes a refused body from its client and drops it as it comes, up to `limit` bytes. A client
/// reads no answer until it has sent its request, and loses one that closes the connection on
/// it.
pub(super) async fn discard(body: Body, limit: usize) {
    let mut body = Limited::new(body, limit);
    while let Some(Ok(_)) = body.frame().await {}
}

impl Head {
    /// What the store needs of the request, made at `now`, whose body means `typed`.
    pub(super) fn context(self, typed: &Value, now: Timestamp) -> WriteContext {
        let request_hash = request_hash(&self.parts.method, &self.parts.uri, &self.agent, typed);
        WriteContext {
            agent: self.agent,
            idempotency: self.idempotency,
            request_hash,
            now,
        }
    }
}

/// A write's body, decompressed as its `Content-Encoding` says, and at most `limit`
/// bytes then.
///
/// # Errors
/// `too-large` (413) for a body over the cap; `unsupported-encoding` (415) for a coding
/// `musterd` doesn't take; bad input (422) for one that can't be read or decompressed.
pub(super) async fn read_body(headers: &HeaderMap, body: Body, limit: usize) -> ApiResult<Bytes> {
    match receive(headers, body, limit).await? {
        (Some(coding), received) => {
            compression::decompress(coding, &received, limit).map(Bytes::from)
        }
        (None, received) => Ok(received),
    }
}

/// A write's body as it was sent, and its coding: at most `limit` bytes, or a little more of a
/// compressed one.
///
/// # Errors
/// [`read_body`]'s, but for what only decompressing tells.
pub(super) async fn receive(
    headers: &HeaderMap,
    body: Body,
    limit: usize,
) -> ApiResult<(Option<Coding>, Bytes)> {
    let coding = compression::request_coding(headers)?;
    let most = if coding.is_some() {
        limit + limit / 64
    } else {
        limit
    };
    let received = Limited::new(body, most)
        .collect()
        .await
        .map_err(|e| {
            if e.is::<LengthLimitError>() {
                compression::too_large(format!("the body is over {limit} bytes"))
            } else {
                bad_input("the body can't be read")
            }
        })?
        .to_bytes();
    Ok((coding, received))
}

/// A body as JSON: empty is `{}`.
fn parse_body(bytes: &[u8]) -> ApiResult<Value> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Object(serde_json::Map::new()));
    }
    serde_json::from_slice(bytes)
        .map_err(|e| bad_input(format!("the body isn't JSON: {}", why(&e))))
}

/// The `Idempotency-Key` header: a Structured Field String, so a quoted value
/// (docs/cli-and-api.md, "The HTTP API"), whose text is an [`IdempotencyKey`].
///
/// # Errors
/// When the header is missing, repeated, not a quoted string, or its text isn't a key.
pub(super) fn idempotency_key(headers: &HeaderMap) -> ApiResult<IdempotencyKey> {
    let mut values = headers.get_all(HEADER_IDEMPOTENCY_KEY).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return Err(bad_input(format!(
            "a write needs exactly one {HEADER_IDEMPOTENCY_KEY} header"
        )));
    };
    parse_key(value)
}

fn parse_key(value: &HeaderValue) -> ApiResult<IdempotencyKey> {
    let not_quoted = || {
        bad_input(format!(
            "{HEADER_IDEMPOTENCY_KEY} is a quoted string, such as \"6f1c\""
        ))
    };
    let text = value.to_str().map_err(|_| not_quoted())?;
    let inner = text
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .ok_or_else(not_quoted)?;
    // A Structured Field String escapes only `\"` and `\\`; anything else after a
    // backslash, and a bare quote, is no string.
    let mut key = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(escaped @ ('"' | '\\')) => key.push(escaped),
                _ => return Err(not_quoted()),
            },
            '"' => return Err(not_quoted()),
            other => key.push(other),
        }
    }
    IdempotencyKey::new(key).map_err(|e| bad_input(format!("{HEADER_IDEMPOTENCY_KEY}: {e}")))
}

// ---- The request hash ---------------------------------------------------------------

/// A body parsed into its `muster_api` type, and that type written back as JSON: the form
/// the request hash covers. Writing it back makes requests that mean the same thing the
/// same JSON: an absent optional field and `null` are both `null`, a default is written
/// out, a lease is its canonical text (`900s` and `15m` are both `15m`), a timestamp is
/// written in UTC, a set of labels in order, and a number as its type.
///
/// # Errors
/// When the body isn't a `B` (bad input), or a `B` can't be written back, which a body type
/// always can (internal).
pub(super) fn typed<B: DeserializeOwned + Serialize>(value: Value) -> ApiResult<(B, Value)> {
    let body: B = serde_json::from_value(value).map_err(|e| bad_input(why(&e)))?;
    let typed = serde_json::to_value(&body)
        .map_err(|_| ApiError::internal("a request body couldn't be written back"))?;
    Ok((body, typed))
}

/// The query as the hash covers it: its pairs decoded and sorted, so a value escaped
/// differently, or parameters given in another order, are the same request. A query that
/// doesn't decode is covered as sent; the handler refuses it anyway.
fn canonical_query(uri: &Uri) -> String {
    let Some(raw) = uri.query() else {
        return String::new();
    };
    match axum::extract::Query::<Vec<(String, String)>>::try_from_uri(uri) {
        Ok(axum::extract::Query(mut pairs)) => {
            pairs.sort();
            let pairs: Vec<Value> = pairs
                .into_iter()
                .map(|(k, v)| Value::Array(vec![Value::String(k), Value::String(v)]))
                .collect();
            format!("pairs:{}", canonical_json(&Value::Array(pairs)))
        }
        Err(_) => format!("raw:{raw}"),
    }
}

/// The SHA-256 of a write request: its method, path, query, agent and body, each
/// length-prefixed, so no two requests share an input (docs/concurrency.md, "Retries and
/// timeouts").
///
/// `body` is the parsed body written back ([`typed`]), hashed as canonical JSON
/// ([`canonical_json`]), and the query is decoded and sorted ([`canonical_query`]): so a
/// request that means the same thing has the same hash however its client spelled it, field
/// order, spacing, `null` for absent and a lease's units included, and a client that builds
/// its body differently on a retry still gets the first answer back. The path is hashed as
/// sent.
pub(super) fn request_hash(
    method: &Method,
    uri: &Uri,
    agent: &AgentId,
    body: &Value,
) -> RequestHash {
    let mut sha = Sha256::new();
    let mut put = |bytes: &[u8]| {
        // A length that doesn't fit 64 bits can't exist; saturating keeps the input distinct.
        sha.update(u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_be_bytes());
        sha.update(bytes);
    };
    put(b"muster-request/1");
    put(method.as_str().as_bytes());
    put(uri.path().as_bytes());
    put(canonical_query(uri).as_bytes());
    put(agent.to_string().as_bytes());
    put(canonical_json(body).as_bytes());
    RequestHash(sha.finalize().into())
}

/// JSON with every object's keys in byte order and no whitespace, whatever order the text
/// had them in.
pub(super) fn canonical_json(value: &Value) -> String {
    fn write(value: &Value, out: &mut String) {
        match value {
            Value::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write(item, out);
                }
                out.push(']');
            }
            Value::Object(map) => {
                let mut entries: Vec<_> = map.iter().collect();
                entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
                out.push('{');
                for (i, (key, item)) in entries.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    // A string and a number always serialise.
                    let _ = write!(out, "{}", Value::String(key.clone()));
                    out.push(':');
                    write(item, out);
                }
                out.push('}');
            }
            scalar => {
                let _ = write!(out, "{scalar}");
            }
        }
    }
    let mut out = String::new();
    write(value, &mut out);
    out
}

// ---- Answers ------------------------------------------------------------------------

/// The response `view` gives, for the store to keep with the write, so a repeat of the
/// request gets exactly these bytes back. It is what the first request sends too.
pub(super) fn stored<T, V: Serialize>(
    status: StatusCode,
    view: impl Fn(&T) -> V + Send + Sync,
) -> impl Fn(&T) -> StoredResponse + Send + Sync {
    move |result| {
        match serde_json::to_vec(&view(result)) {
        Ok(body) => StoredResponse {
            status: status.as_u16(),
            content_type: "application/json".to_owned(),
            body,
        },
        // A view always serialises. If one ever doesn't, the write has happened and the
        // client is told so, as an internal error: never a success with no body.
        Err(_) => StoredResponse {
            status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
            content_type: PROBLEM_JSON.to_owned(),
            body: br#"{"type":"https://muster.local/errors/internal","title":"Internal error","status":500,"detail":"the answer could not be written","code":9}"#.to_vec(),
        },
    }
    }
}

/// A task, as every answer about one shows it.
pub(super) fn task_view(task: &muster_core::Task) -> muster_api::TaskView {
    muster_api::TaskView::from(task)
}

/// The response for a write that answers `204 No Content`.
pub(super) fn no_content() -> impl Fn(&()) -> StoredResponse + Send + Sync {
    |()| StoredResponse {
        status: StatusCode::NO_CONTENT.as_u16(),
        content_type: String::new(),
        body: Vec::new(),
    }
}

/// A stored response, as it was first sent.
fn response_of(stored: StoredResponse) -> Response {
    let status = StatusCode::from_u16(stored.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = Response::new(Body::from(stored.body));
    *response.status_mut() = status;
    if !stored.content_type.is_empty()
        && let Ok(value) = HeaderValue::from_str(&stored.content_type)
    {
        response.headers_mut().insert(header::CONTENT_TYPE, value);
    }
    response
}

/// The answer to a write: the response `respond` makes of a fresh result, the one stored
/// the first time for a repeat.
pub(super) fn reply<T>(
    written: Written<T>,
    respond: &(impl Fn(&T) -> StoredResponse + Send + Sync),
) -> Response {
    match written {
        Written::Fresh(result) => response_of(respond(&result)),
        Written::Replayed(first) => response_of(first),
    }
}

/// A read's answer: `200` with a JSON body.
pub(super) fn json<V: Serialize>(view: &V) -> ApiResult<Response> {
    let body = serde_json::to_vec(view)
        .map_err(|_| ApiError::internal("the answer could not be written"))?;
    Ok(response_of(StoredResponse {
        status: StatusCode::OK.as_u16(),
        content_type: "application/json".to_owned(),
        body,
    }))
}
