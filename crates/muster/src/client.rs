//! The blocking HTTP client of `musterd`'s `/v1` API (docs/cli-and-api.md, "The HTTP
//! API"; docs/concurrency.md, "Retries and timeouts").
//!
//! - **HTTP, HTTPS or a Unix socket, no proxy:** plain HTTP on the tailnet, a VPN or
//!   loopback; HTTPS through rustls, checked against the operating system's certificate
//!   store, for a TLS reverse proxy; HTTP over `local` mode's socket (docs/topology.md,
//!   "Peer-check modes"). `HTTP_PROXY` in a worker's environment must not carry the
//!   machine token somewhere else. Redirects aren't followed, for the same reason.
//! - **The CLI does the retrying.** A transport error or a timeout is retried until
//!   the deadline, and only then is the server unreachable (exit 6). An attempt is
//!   given 2.5 s, more than the store's own 2 s budget for a call plus the network, so
//!   a claim the store would finish in 1 to 2 s is waited for and not sent again; the
//!   deadline is 5 s, two such attempts. While no attempt has reached the server (no
//!   connection was made: refused, host not found, no route, a failed TLS handshake, a
//!   socket the user may not open, connect timeout) the CLI gives up at 3 s (requirement
//!   N7). Import adds 70 s to the attempt and overall deadline. The 3 s bound only
//!   resolving and connecting: an attempt that connects within them has until the 5 s
//!   deadline for its answer. A write carries one idempotency key, made when the write
//!   starts and sent again with every retry, so a request the server did see is never
//!   applied twice. An answer from the server, a problem included, ends the loop:
//!   `musterd` retries its own conflicts.
//! - **A busy read is sent again.** `musterd` answers busy (exit 5) to a task list or
//!   history that waited too long for a turn, so a `GET` answered busy is sent again, up to
//!   twice, a second apart, each time as a request of its own with its own deadline. One
//!   busy page then doesn't fail a command that reads several. A busy write is the caller's
//!   to repeat.
//! - **zstd both ways** (docs/cli-and-api.md, "Compression"). Every request asks for a zstd
//!   answer, and a body over 1 KiB is sent compressed, unless it carries a claim token: no
//!   compressed length may depend on a token. A server that answers 415 gets the request
//!   once more as it is, under the same key, and every later one uncompressed.
//! - **Problems become errors.** An error response's `application/problem+json`
//!   body is a `muster_api::Problem`; its code is the exit code.
//! - **An attempt may go through the helper** (docs/cli-and-api.md, "The connection helper"),
//!   which sends it over a connection it keeps open (`helper`). Everything above stays
//!   here, in the CLI: the helper sends one attempt's bytes once. A helper that can't take the
//!   attempt leaves it to this client's own connection, within the same limits. Waits, imports
//!   and streamed answers never go through it.
//! - **A streamed answer is read as it comes** ([`Client::stream_ndjson`], `muster export`):
//!   its request is retried as any other until the answer's headers arrive, then its body
//!   is given 6 minutes and never retried, since its lines are already passed on. An
//!   answer that breaks off is [`ClientError::Broken`] (exit 6), never a whole one.

use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::io::{self, BufRead as _, BufReader, Read};
use std::time::Instant;

use muster_api::{
    API_VERSION, CliVersion, HEADER_AGENT, HEADER_AGENT_KIND, HEADER_AGENT_LAUNCHER,
    HEADER_AGENT_ORCHESTRATOR, HEADER_AGENT_PASSIVE, HEADER_AGENT_RUN, HEADER_API_VERSION,
    HEADER_CLI_VERSION, HEADER_IDEMPOTENCY_KEY, HEADER_MIN_CLI_VERSION, ImportFormat, Method,
    Problem, ProjectGraph, TaskDetail, cli_too_old,
};
use muster_core::{
    AgentId, AgentKind, DisplayStatus, ExitCode, IdempotencyKey, ProjectKey, TaskId,
};
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize};
use ureq::http;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{Connector as _, DefaultConnector};

use crate::config::{Launch, MachineToken, ServerUrl};

/// This CLI's version, sent as `Muster-CLI-Version`.
const CLI_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The shortest time an attempt is given to resolve or to connect, however near N7's limit
/// is: ureq reads a connect timeout of zero as 1 s.
const SHORTEST_CONNECT: Duration = Duration::from_millis(10);

/// A request body over this many bytes is sent compressed.
const COMPRESS_OVER: usize = 1024;

/// The content coding the CLI sends and asks for.
const ZSTD: &str = "zstd";

/// The largest answer once decompressed: what ureq reads of one at most. For a streamed
/// answer, the largest line. The largest answer this CLI asks `musterd` for is a task with one
/// page of its notes or of its events ([`Client::task_detail`]). A page ends with the entry
/// that takes it to 4 Mi characters or past it, so it holds up to 16 MiB in four-byte text,
/// and its last entry is a note of at most one request body (4 MiB) or an event that holds a
/// body before and after an edit (8 MiB).
const MAX_ANSWER: u64 = 32 * 1024 * 1024;

/// How long a streamed answer's body may take once its headers have arrived: the server's
/// bound on an export, 4 minutes (`muster_store::EXPORT_TIMEOUT`), and two minutes more for
/// the network and the last pages in flight.
const STREAMED_BODY: Duration = Duration::from_mins(6);

/// The extra time an import's attempt and request are given: the store's 60 s import deadline
/// (docs/concurrency.md, "Retries and timeouts") and 10 s more, since that deadline starts
/// only once the server has the whole file and has decoded it: a slow upload fits too.
const IMPORT_WAIT: Duration = Duration::from_secs(70);

/// How long a request may take, and how it is retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    /// The longest one attempt may take: above the store's 2 s budget for a call, plus
    /// the network, so that a slow answer is waited for and not abandoned and resent.
    pub attempt: Duration,
    /// The longest an attempt may take to resolve the server's name, and again to open
    /// its connection. Under half of `attempt`, so that an attempt that runs out of
    /// its whole time has reached the server.
    pub connect: Duration,
    /// The longest a request may take in all, retries included: two attempts.
    pub deadline: Duration,
    /// The longest the CLI keeps trying to connect while no attempt has reached the
    /// server (N7: a server that can't be connected to is exit 6 within 3 s). It bounds
    /// resolving and connecting only. Once an attempt has connected, `deadline` rules, and
    /// so it does once the helper wrote the request to a connection it had kept, though that
    /// had died and the server is gone (N7's exception): the request may have arrived.
    pub unreachable: Duration,
    /// The pause between attempts, jittered by half either way.
    pub backoff: Duration,
    /// How many more times a read the server answers busy (exit 5) is sent. A write is
    /// never sent again for a busy answer.
    pub busy_retries: u32,
    /// The pause before a busy read is sent again: the busy answer's `Retry-After`.
    pub busy_pause: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            attempt: Duration::from_millis(2500),
            connect: Duration::from_secs(1),
            deadline: Duration::from_secs(5),
            unreachable: Duration::from_secs(3),
            backoff: Duration::from_millis(100),
            busy_retries: 2,
            busy_pause: Duration::from_secs(1),
        }
    }
}

impl Policy {
    /// What an attempt that starts `elapsed` into a request is given. The deadline bounds
    /// every attempt. Until one has `reached` the server, `unreachable` also bounds
    /// resolving and connecting, which ureq times apart: each gets at most half of what
    /// is left, so the two together end in time. It doesn't bound the whole attempt, so
    /// one that connects is waited for as long as any other.
    fn limits(&self, reached: bool, elapsed: Duration) -> Limits {
        let whole = self.attempt.min(self.deadline.saturating_sub(elapsed));
        let connect = if reached {
            self.connect
        } else {
            let left = self.unreachable.min(self.deadline).saturating_sub(elapsed);
            self.connect.min(left / 2).max(SHORTEST_CONNECT)
        };
        Limits { whole, connect }
    }
}

/// What one attempt is given.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// For all of it, from resolving the name to the last byte of the answer.
    pub(crate) whole: Duration,
    /// For resolving the name, and again for opening the connection.
    pub(crate) connect: Duration,
}

#[cfg(unix)]
impl Limits {
    /// What is left of them once `spent` has gone on a helper that didn't take the attempt.
    fn less(self, spent: Duration) -> Self {
        Self {
            whole: self.whole.saturating_sub(spent).max(SHORTEST_CONNECT),
            ..self
        }
    }
}

/// Whether a client's reads record its agent, as every request does by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Reads {
    /// Each request records the agent and refreshes its `last_seen`.
    #[default]
    Recorded,
    /// Each `GET` carries `Muster-Agent-Passive: true`, so it leaves the agent as it was:
    /// for a view that reads as `<machine>:human` without making the human look present.
    /// A write is sent as ever, and records the agent.
    Passive,
}

/// A client of one `musterd`, acting as one agent.
#[derive(Debug)]
pub struct Client {
    agent: ureq::Agent,
    server: ServerUrl,
    token: MachineToken,
    identity: AgentId,
    kind: Option<AgentKind>,
    /// What started the agent, sent as `Muster-Agent-Launcher`, `Muster-Agent-Run` and
    /// `Muster-Agent-Orchestrator`.
    launch: Launch,
    /// Whether its reads leave the agent unrecorded (`Muster-Agent-Passive`).
    reads: Reads,
    policy: Policy,
    /// Set once the server has refused a compressed body.
    send_plain: AtomicBool,
    /// The way to the helper that keeps a connection open. None, and every attempt is made
    /// over this client's own.
    #[cfg(unix)]
    helper: Option<crate::helper::Relay>,
}

impl Client {
    /// A client for `server`, authorised by this machine's `token`, naming `identity`
    /// as the agent (`Muster-Agent`) and `kind` as what it is, when that is known.
    pub fn new(
        server: ServerUrl,
        token: MachineToken,
        identity: AgentId,
        kind: Option<AgentKind>,
    ) -> Self {
        Self::with_policy(server, token, identity, kind, Policy::default())
    }

    /// As [`Client::new`], with another timeout and retry policy.
    pub fn with_policy(
        server: ServerUrl,
        token: MachineToken,
        identity: AgentId,
        kind: Option<AgentKind>,
        policy: Policy,
    ) -> Self {
        let roots = RootCerts::PlatformVerifier;
        Self::with_roots(server, token, identity, kind, policy, roots)
    }

    /// As [`Client::with_policy`], checking an HTTPS server's certificate against `roots`:
    /// a test's own CA.
    fn with_roots(
        server: ServerUrl,
        token: MachineToken,
        identity: AgentId,
        kind: Option<AgentKind>,
        policy: Policy,
        roots: RootCerts,
    ) -> Self {
        let config = agent_config(roots).build();
        Self {
            agent: agent_for(&server, config),
            server,
            token,
            identity,
            kind,
            launch: Launch::default(),
            reads: Reads::Recorded,
            policy,
            send_plain: AtomicBool::new(false),
            #[cfg(unix)]
            helper: None,
        }
    }

    /// This client, making its ordinary attempts through `helper`, or over its own connection
    /// with none.
    #[cfg(unix)]
    #[must_use]
    pub(crate) fn with_helper(mut self, helper: Option<crate::helper::Relay>) -> Self {
        self.helper = helper;
        self
    }

    /// This client, naming `launch`'s launcher, run and orchestrator on every request: what
    /// started the agent, which [`Launch::from_env`] reads from `MUSTER_LAUNCHER`, `MUSTER_RUN`
    /// and `MUSTER_ORCHESTRATOR`.
    #[must_use]
    pub fn with_launch(mut self, launch: Launch) -> Self {
        self.launch = launch;
        self
    }

    /// The agent that orchestrates this client's, if its launcher named one.
    pub const fn orchestrator(&self) -> Option<&AgentId> {
        self.launch.orchestrator.as_ref()
    }

    /// This client, its reads `reads`: [`Reads::Passive`] sends `Muster-Agent-Passive`
    /// on every `GET`, and on nothing else.
    #[must_use]
    pub const fn with_reads(mut self, reads: Reads) -> Self {
        self.reads = reads;
        self
    }

    /// This client, sending a read the server answers busy again `retries` times instead of
    /// the policy's. `muster run` asks for none: it counts its own repeats of the one read
    /// it can't do without.
    #[must_use]
    pub const fn with_busy_retries(mut self, retries: u32) -> Self {
        self.policy.busy_retries = retries;
        self
    }

    /// The agent this client acts as.
    pub const fn agent(&self) -> &AgentId {
        &self.identity
    }

    /// This client, giving each attempt and the whole request `extra` more time: for a read
    /// the server holds open, `GET /v1/inbox`'s `wait`. Connecting is bounded as before, so a
    /// server that can't be reached is still exit 6 within 3 seconds (N7). It never goes through
    /// the helper, whose places are for calls that end soon.
    #[must_use]
    pub fn waiting(&self, extra: Duration) -> Self {
        Self {
            agent: self.agent.clone(),
            server: self.server.clone(),
            token: self.token.clone(),
            identity: self.identity.clone(),
            kind: self.kind,
            launch: self.launch.clone(),
            reads: self.reads,
            policy: Policy {
                attempt: self.policy.attempt.saturating_add(extra),
                deadline: self.policy.deadline.saturating_add(extra),
                ..self.policy
            },
            send_plain: AtomicBool::new(self.send_plain.load(Ordering::Relaxed)),
            #[cfg(unix)]
            helper: None,
        }
    }

    /// `GET /v1{path}?{query}`, and its answer.
    ///
    /// `path` starts with `/` and holds only what needs no escaping: ids, which are
    /// slugs. `query` pairs are escaped here.
    ///
    /// # Errors
    /// [`ClientError`]: a problem from the server, or no answer before the deadline.
    pub fn read<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T, ClientError> {
        self.send(Method::Get, path, query, None)
    }

    /// `GET /v1/projects/{key}/graph`: the project's tasks whose display status is in
    /// `frontier` and those within `hops` `blocks` links of one. The server's own frontier and
    /// hops for an empty `frontier` and no `hops`. A server older than the route answers
    /// `no such route`, exit 2.
    ///
    /// # Errors
    /// As [`Client::read`].
    pub fn project_graph(
        &self,
        project: &ProjectKey,
        frontier: &[DisplayStatus],
        hops: Option<u8>,
    ) -> Result<ProjectGraph, ClientError> {
        let statuses: Vec<String> = frontier.iter().map(ToString::to_string).collect();
        let hops = hops.map(|n| n.to_string());
        let query: Vec<(&str, &str)> = statuses
            .iter()
            .map(|status| ("frontier", status.as_str()))
            .chain(hops.as_deref().map(|n| ("hops", n)))
            .collect();
        self.read(&format!("/projects/{project}/graph"), &query)
    }

    /// `GET /v1/tasks/{id}`: the task and its links, with every one of its notes and events
    /// when asked for. `musterd` sends them in pages, so this follows `notes_next` and
    /// `events_next` to the end, a list at a time; the task and links are the first
    /// answer's. A note or event written between two pages comes with a later one. A server
    /// from before the pages sends everything at once and no cursor.
    ///
    /// # Errors
    /// As [`Client::read`], for any of the pages.
    pub fn task_detail(
        &self,
        id: &TaskId,
        notes: bool,
        events: bool,
    ) -> Result<TaskDetail, ClientError> {
        self.task_pages(id, notes, events, false)
    }

    /// [`Client::task_detail`] with its notes, those from outside with their text, which
    /// `musterd` gives only to a person (docs/security.md, "What people write on a pull
    /// request"). Nothing may ask for this by itself: only what a person just asked for.
    ///
    /// # Errors
    /// As [`Client::task_detail`], and exit 1 for anybody but a person.
    pub fn task_detail_with_outside(
        &self,
        id: &TaskId,
        events: bool,
    ) -> Result<TaskDetail, ClientError> {
        self.task_pages(id, true, events, true)
    }

    fn task_pages(
        &self,
        id: &TaskId,
        notes: bool,
        events: bool,
        outside: bool,
    ) -> Result<TaskDetail, ClientError> {
        let path = format!("/tasks/{id}");
        // What each page of the notes asks for.
        let of_notes: &[_] = if outside {
            &[("notes", "true"), ("outside", "true")]
        } else {
            &[("notes", "true")]
        };
        // One list an answer, so it holds one page and stays under `MAX_ANSWER`: the server
        // cuts a page by characters, and text of three or four bytes each is that much larger.
        let first: &[_] = match (notes, events) {
            (true, _) => of_notes,
            (false, true) => &[("events", "true")],
            (false, false) => &[],
        };
        let mut detail: TaskDetail = self.read(&path, first)?;
        if notes && events {
            let page: TaskDetail = self.read(&path, &[("events", "true")])?;
            detail.events = page.events;
            detail.events_next = page.events_next;
        }
        while let Some(after) = detail.notes_next.take() {
            let mut query = of_notes[..1].to_vec();
            query.push(("notes_after", after.as_str()));
            let page: TaskDetail = self.read(&path, &query)?;
            detail
                .notes
                .get_or_insert_default()
                .extend(page.notes.unwrap_or_default());
            detail.notes_next = page.notes_next;
        }
        while let Some(after) = detail.events_next.take() {
            let query = [("events", "true"), ("events_after", after.as_str())];
            let page: TaskDetail = self.read(&path, &query)?;
            detail
                .events
                .get_or_insert_default()
                .extend(page.events.unwrap_or_default());
            detail.events_next = page.events_next;
        }
        Ok(detail)
    }

    /// `GET /v1{path}?{query}` returning `application/x-ndjson`, read as it arrives: each line
    /// is validated as `T` and handed to `each` as raw JSON (without its newline), so extra
    /// fields a newer server sends are kept, and only one line is held at a time. An empty
    /// body hands over nothing.
    ///
    /// The request is retried as any other until the answer's headers arrive; then the body
    /// has 6 minutes and is never retried, since `each` has seen its first lines.
    ///
    /// # Errors
    /// [`NdjsonError::Client`]: a problem from the server, no answer before the deadline, an
    /// unreadable or oversized line, or an answer that broke off ([`ClientError::Broken`]),
    /// any of them possibly after `each` has had some lines; [`NdjsonError::Each`]: what
    /// `each` failed with, which ends the read.
    pub fn stream_ndjson<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        mut each: impl FnMut(&str) -> io::Result<()>,
    ) -> Result<(), NdjsonError> {
        debug_assert!(path.starts_with('/'), "{path}");
        let request = Prepared {
            content_type: "application/json",
            method: Method::Get,
            uri: format!("{}/v1{path}{}", self.origin(), query_string(query)),
            accept: "application/x-ndjson",
            body: None,
            key: None,
        };
        let response = self.retrying_with(&mut false, |limits| self.open(&request, limits))?;
        let (status, versions, zstd) = head(&response);
        check_versions(&versions).map_err(ClientError::from)?;
        let body = response.into_body();
        if !(200..300).contains(&status) {
            let body = body
                .into_with_config()
                .limit(MAX_ANSWER)
                .read_to_vec()
                .map_err(|e| self.broken(e.into_io()))?;
            let reply = Reply {
                status,
                versions,
                zstd,
                body,
            }
            .decompressed()?;
            return Err(error_reply::<()>(&reply).unwrap_err().into());
        }
        let reader = body.into_reader();
        let reader: Box<dyn Read> = if zstd {
            Box::new(
                zstd::stream::read::Decoder::new(reader)
                    .map_err(ResponseError::Undecompressible)
                    .map_err(ClientError::from)?,
            )
        } else {
            Box::new(reader)
        };
        let mut reader = BufReader::new(reader);
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = (&mut reader)
                .take(MAX_ANSWER + 1)
                .read_until(b'\n', &mut line)
                .map_err(|e| self.broken(e))?;
            if read == 0 {
                return Ok(());
            }
            if line.last() != Some(&b'\n')
                && u64::try_from(line.len()).map_or(true, |length| length > MAX_ANSWER)
            {
                return Err(ClientError::from(ResponseError::TooLarge).into());
            }
            let raw = line.strip_suffix(b"\n").unwrap_or(&line);
            let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
            let unreadable = |e| ClientError::from(ResponseError::Unreadable(e));
            let text = core::str::from_utf8(raw)
                .map_err(|e| unreadable(<serde_json::Error as serde::de::Error>::custom(e)))?;
            let _: T = serde_json::from_str(text).map_err(unreadable)?;
            each(text).map_err(NdjsonError::Each)?;
        }
    }

    /// A streamed answer that broke off while it was read.
    fn broken(&self, source: io::Error) -> ClientError {
        ClientError::Broken {
            server: self.server.clone(),
            source,
        }
    }

    /// `GET /metrics`: the Prometheus text `musterd` serves outside `/v1` and its
    /// contract, behind the same machine token (docs/operations.md, "Metrics"). The UI
    /// reads it; no command does. Its version headers aren't checked, since it is
    /// outside `/v1`.
    ///
    /// # Errors
    /// [`ClientError`]: a problem or a status from the server, or no answer before the
    /// deadline.
    pub fn read_metrics(&self) -> Result<String, ClientError> {
        let request = Prepared {
            content_type: "application/json",
            method: Method::Get,
            uri: format!("{}/metrics", self.origin()),
            accept: "text/plain",
            body: None,
            key: None,
        };
        let reply = self.exchange(&request, &mut false)?.decompressed()?;
        if !reply.succeeded() {
            return error_reply(&reply);
        }
        Ok(String::from_utf8_lossy(&reply.body).into_owned())
    }

    /// A write with a JSON `body`, and its answer. It takes a new idempotency key,
    /// which every retry of this write repeats.
    ///
    /// # Errors
    /// As [`Client::read`].
    pub fn write<B: Serialize, T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: &B,
    ) -> Result<T, ClientError> {
        let body = serde_json::to_vec(body).map_err(ResponseError::Unencodable)?;
        self.send(method, path, &[], Some(body))
    }

    /// A write without a body (`unblock`, an unlink), and its answer.
    ///
    /// # Errors
    /// As [`Client::read`].
    pub fn write_empty<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
    ) -> Result<T, ClientError> {
        self.send(method, path, &[], None)
    }

    /// A write without a body whose target a query narrows, such as `unsubscribe`'s
    /// `?project=`, and its answer. The query is part of the request the idempotency
    /// key stands for, so every retry sends it unchanged.
    ///
    /// # Errors
    /// As [`Client::read`].
    pub fn write_empty_with_query<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T, ClientError> {
        self.send(method, path, query, None)
    }

    /// One file in `format`, with one key across retries, and `project`, the one to create if
    /// the file names none. The server gets 60 s for the transaction alone, in addition to
    /// receiving and decoding the file.
    ///
    /// # Errors
    /// Any [`ClientError`], with what [`ImportFailed`] says of whether the import may have
    /// committed, whatever the error says.
    pub(crate) fn import(
        &self,
        format: ImportFormat,
        project: Option<&ProjectKey>,
        body: Vec<u8>,
    ) -> Result<muster_api::ImportReport, ImportFailed> {
        let key = new_key().map_err(|e| ImportFailed {
            error: ClientError::Key(e),
            cut_off: false,
            status: None,
        })?;
        let (from, content_type) = match format {
            ImportFormat::Muster => ("muster", "application/x-ndjson"),
            ImportFormat::Beads => ("beads", "application/x-beads-ndjson"),
            ImportFormat::Markdown => ("markdown", "text/markdown"),
        };
        let mut query = vec![("from", from)];
        query.extend(project.map(|key| ("project", key.as_str())));
        let request = Prepared {
            method: Method::Post,
            uri: format!("{}/v1/import{}", self.origin(), query_string(&query)),
            content_type,
            accept: "application/json",
            body: Some(body),
            key: Some(key),
        };
        let mut cut_off = false;
        let mut status = None;
        self.waiting(IMPORT_WAIT)
            .exchange(&request, &mut cut_off)
            .and_then(|reply| {
                status = Some(reply.status);
                interpret(&reply.decompressed()?)
            })
            .map_err(|error| ImportFailed {
                error,
                cut_off,
                status,
            })
    }

    fn send<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Vec<u8>>,
    ) -> Result<T, ClientError> {
        debug_assert!(path.starts_with('/'), "{path}");
        let key = match method {
            Method::Get => None,
            _ => Some(new_key().map_err(ClientError::Key)?),
        };
        let request = Prepared {
            content_type: "application/json",
            method,
            uri: format!("{}/v1{path}{}", self.origin(), query_string(query)),
            accept: "application/json",
            body,
            key,
        };
        let mut retries = match method {
            Method::Get => self.policy.busy_retries,
            _ => 0,
        };
        let mut cut_off = false;
        loop {
            let reply = self.exchange(&request, &mut cut_off)?.decompressed()?;
            match interpret(&reply) {
                Err(e) if retries > 0 && e.exit_code() == ExitCode::Busy => {
                    retries -= 1;
                    std::thread::sleep(self.policy.busy_pause);
                }
                Err(ClientError::Server(p))
                    if cut_off && method != Method::Get && p.code() == ExitCode::Busy =>
                {
                    return Err(ClientError::Server(may_have_committed(p)));
                }
                answer => return answer,
            }
        }
    }

    fn origin(&self) -> &str {
        if self.server.socket_path().is_some() {
            // Only the HTTP request uses this origin. The Unix connector uses the path.
            "http://localhost"
        } else {
            self.server.as_str()
        }
    }

    /// Sends `request`, its body compressed if it is over [`COMPRESS_OVER`] and carries no
    /// claim token, and returns the answer as it came, so that the caller sees its status
    /// even if it doesn't decompress. A server that answers 415 gets the
    /// request once more as it is, under the same key, and this client compresses no later
    /// body. `cut_off` is set as [`Self::retrying_with`] says.
    fn exchange(&self, request: &Prepared, cut_off: &mut bool) -> Result<Reply, ClientError> {
        if !self.send_plain.load(Ordering::Relaxed)
            && let Some(body) = request
                .body
                .as_ref()
                .filter(|b| {
                    // Export lines contain only tokenless views.
                    b.len() > COMPRESS_OVER
                        && (request.content_type == "application/x-ndjson" || !carries_token(b))
                })
            // Compressing in memory doesn't fail, and the body can go as it is if it did.
            && let Ok(compressed) = zstd::bulk::compress(body, zstd::DEFAULT_COMPRESSION_LEVEL)
        {
            let reply = self.retrying(request, Some(&compressed), cut_off)?;
            if reply.status != http::StatusCode::UNSUPPORTED_MEDIA_TYPE.as_u16() {
                return Ok(reply);
            }
            self.send_plain.store(true, Ordering::Relaxed);
        }
        self.retrying(request, None, cut_off)
    }

    /// Sends `request` until the server answers, or time runs out: the policy's
    /// `unreachable` while no attempt has reached the server, its `deadline` after one has.
    /// An attempt in flight ends by [`Policy::limits`].
    ///
    /// When it gives up, it reports one cause: the last failure that wasn't the
    /// deadline's own timeout (see [`cut_short`]), or that timeout if nothing else failed.
    /// An attempt cut to the few milliseconds the deadline had left would otherwise
    /// replace `Connection refused` with `timeout: global`, on some runs and not others.
    fn retrying(
        &self,
        request: &Prepared,
        compressed: Option<&[u8]>,
        cut_off: &mut bool,
    ) -> Result<Reply, ClientError> {
        self.retrying_with(cut_off, |limits| self.attempt(request, compressed, limits))
    }

    /// [`Self::retrying`] with any `attempt`, given the [`Limits`] of each. `cut_off` is set
    /// once an attempt has failed after it began to write its request ([`wire`]), so the
    /// server may have applied it; it is never cleared. Such an attempt has also reached
    /// the server.
    fn retrying_with<R>(
        &self,
        cut_off: &mut bool,
        mut attempt: impl FnMut(Limits) -> Result<R, ureq::Error>,
    ) -> Result<R, ClientError> {
        let start = Instant::now();
        let mut cause = None;
        let mut reached = false;
        loop {
            let limits = self.policy.limits(reached, start.elapsed());
            wire::forget();
            let failure = match attempt(limits) {
                Ok(reply) => return Ok(reply),
                Err(e) => e,
            };
            let written = wire::written();
            // Before any return: an answer ureq refuses to read ends the call at once.
            *cut_off |= written;
            if !is_transport(&failure) {
                return Err(ClientError::Request(failure));
            }
            let cut = cut_short(&failure, limits, &self.policy);
            reached |= written;
            let limit = self.limit(reached);
            let pause = jitter(self.policy.backoff);
            if start.elapsed() + pause >= limit {
                return Err(ClientError::Unreachable {
                    server: self.server.clone(),
                    deadline: limit,
                    source: reported(cause, failure, cut),
                });
            }
            if !cut {
                cause = Some(failure);
            }
            std::thread::sleep(pause);
        }
    }

    /// The longest the request may go on: the whole deadline once an attempt has
    /// reached the server, and N7's shorter one until then.
    fn limit(&self, reached: bool) -> Duration {
        if reached {
            self.policy.deadline
        } else {
            self.policy.unreachable.min(self.policy.deadline)
        }
    }

    /// One attempt: the request out, the whole answer in, within `limits`. `compressed` is
    /// the request's body in zstd, sent in its place.
    fn attempt(
        &self,
        request: &Prepared,
        compressed: Option<&[u8]>,
        limits: Limits,
    ) -> Result<Reply, ureq::Error> {
        let mut builder = self.builder(request);
        if compressed.is_some() {
            builder = builder.header(http::header::CONTENT_ENCODING, ZSTD);
        }
        let body = compressed.or(request.body.as_deref());
        if body.is_some() {
            builder = builder.header(http::header::CONTENT_TYPE, request.content_type);
        }
        #[cfg(unix)]
        let limits = if let Some(helper) = &self.helper {
            let began = Instant::now();
            if let Some(answer) = helper.attempt(self.origin(), &builder, body, limits) {
                return answer.map(Reply::from);
            }
            limits.less(began.elapsed())
        } else {
            limits
        };
        send_once(&self.agent, builder, body, limits).map(Reply::from)
    }

    /// One attempt at a streamed answer, a `GET` with no body: the request out and the
    /// answer's headers in, within `limits`; its body then has [`STREAMED_BODY`].
    fn open(
        &self,
        request: &Prepared,
        limits: Limits,
    ) -> Result<http::Response<ureq::Body>, ureq::Error> {
        let http = self.builder(request).body(())?;
        self.agent.run(
            self.agent
                .configure_request(http)
                .timeout_resolve(Some(limits.connect))
                .timeout_connect(Some(limits.connect))
                .timeout_send_request(Some(limits.whole))
                .timeout_recv_response(Some(limits.whole))
                .timeout_recv_body(Some(STREAMED_BODY))
                .build(),
        )
    }

    /// `request`'s method, address and headers: the token, the agent and what it asks for.
    fn builder(&self, request: &Prepared) -> http::request::Builder {
        let mut builder = http::Request::builder()
            .method(http_method(request.method))
            .uri(&request.uri)
            .header(
                http::header::AUTHORIZATION,
                format!("Bearer {}", self.token.expose()),
            )
            .header(http::header::ACCEPT, request.accept)
            .header(http::header::ACCEPT_ENCODING, ZSTD)
            .header(HEADER_AGENT, self.identity.to_string())
            .header(HEADER_CLI_VERSION, CLI_VERSION);
        if let Some(kind) = self.kind.and_then(kind_text) {
            builder = builder.header(HEADER_AGENT_KIND, kind);
        }
        if let Some(launcher) = &self.launch.launcher {
            builder = builder.header(HEADER_AGENT_LAUNCHER, launcher.as_str());
        }
        if let Some(orchestrator) = &self.launch.orchestrator {
            builder = builder.header(HEADER_AGENT_ORCHESTRATOR, orchestrator.to_string());
        }
        if let Some(run) = &self.launch.run {
            builder = builder.header(HEADER_AGENT_RUN, run.as_str());
        }
        if self.reads == Reads::Passive && matches!(request.method, Method::Get) {
            builder = builder.header(HEADER_AGENT_PASSIVE, "true");
        }
        if let Some(key) = &request.key {
            // A Structured Field String, so quoted (IETF draft -09).
            builder = builder.header(HEADER_IDEMPOTENCY_KEY, format!("\"{key}\""));
        }
        builder
    }
}

/// How an agent of a `musterd` is set up, the CLI's and the helper's: no redirect, no proxy, and
/// HTTPS through rustls, checked against `roots`.
pub(crate) fn agent_config(
    roots: RootCerts,
) -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .proxy(None)
        .tls_config(
            TlsConfig::builder()
                .provider(TlsProvider::Rustls)
                .root_certs(roots)
                .build(),
        )
        .user_agent(user_agent())
}

/// The `User-Agent` of every request.
pub(crate) fn user_agent() -> String {
    format!("muster/{CLI_VERSION}")
}

/// Sends one request over `agent`, once, and reads its whole answer, within `limits`: what the
/// CLI does over its own connection, and the helper over the one it keeps.
pub(crate) fn send_once(
    agent: &ureq::Agent,
    request: http::request::Builder,
    body: Option<&[u8]>,
    limits: Limits,
) -> Result<http::Response<Vec<u8>>, ureq::Error> {
    macro_rules! limited {
        ($request:expr) => {
            agent
                .configure_request($request)
                .timeout_global(Some(limits.whole))
                .timeout_resolve(Some(limits.connect))
                .timeout_connect(Some(limits.connect))
                .build()
        };
    }
    let response = match body {
        Some(body) => agent.run(limited!(request.body(body)?))?,
        None => agent.run(limited!(request.body(())?))?,
    };
    let (head, mut body) = response.into_parts();
    let body = body.read_to_vec()?;
    Ok(http::Response::from_parts(head, body))
}

/// An answer's status, version headers, and whether its body is zstd.
fn head<B>(response: &http::Response<B>) -> (u16, Versions, bool) {
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
    };
    let versions = Versions {
        api: header(HEADER_API_VERSION),
        min_cli: header(HEADER_MIN_CLI_VERSION),
    };
    let zstd = header(http::header::CONTENT_ENCODING.as_str())
        .is_some_and(|coding| coding.trim().eq_ignore_ascii_case(ZSTD));
    (response.status().as_u16(), versions, zstd)
}

/// Whether a request body carries a claim token, as `renew`'s and `release`'s do, and
/// `close`'s and `block`'s from the holder. Such a body is never compressed, as the claim's
/// answer never is, so that no compressed length depends on a token. A body that can't be
/// read as an object counts as carrying one.
fn carries_token(body: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct Fields {
        token: Option<IgnoredAny>,
    }
    serde_json::from_slice::<Fields>(body).map_or(true, |fields| fields.token.is_some())
}

/// A request ready to send: the same bytes, headers and key on every attempt.
#[derive(Debug)]
struct Prepared {
    content_type: &'static str,
    method: Method,
    uri: String,
    accept: &'static str,
    body: Option<Vec<u8>>,
    key: Option<IdempotencyKey>,
}

/// What a server answered, read whole.
#[derive(Debug)]
struct Reply {
    status: u16,
    versions: Versions,
    /// Whether `body` is still zstd, as it arrived.
    zstd: bool,
    body: Vec<u8>,
}

impl From<http::Response<Vec<u8>>> for Reply {
    fn from(response: http::Response<Vec<u8>>) -> Self {
        let (status, versions, zstd) = head(&response);
        Self {
            status,
            versions,
            zstd,
            body: response.into_body(),
        }
    }
}

impl Reply {
    /// Whether the status says the request succeeded (2xx).
    fn succeeded(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// The same answer with its body decompressed.
    fn decompressed(mut self) -> Result<Self, ClientError> {
        if self.zstd {
            let mut body = Vec::new();
            zstd::stream::read::Decoder::with_buffer(self.body.as_slice())
                .and_then(|decoder| decoder.take(MAX_ANSWER + 1).read_to_end(&mut body))
                .map_err(ResponseError::Undecompressible)?;
            if u64::try_from(body.len()).map_or(true, |length| length > MAX_ANSWER) {
                return Err(ResponseError::TooLarge.into());
            }
            self.body = body;
            self.zstd = false;
        }
        Ok(self)
    }
}

/// The version headers of a response, as sent.
#[derive(Debug, Default)]
struct Versions {
    api: Option<String>,
    min_cli: Option<String>,
}

const fn http_method(m: Method) -> http::Method {
    match m {
        Method::Get => http::Method::GET,
        Method::Post => http::Method::POST,
        Method::Patch => http::Method::PATCH,
        Method::Delete => http::Method::DELETE,
    }
}

const fn kind_text(kind: AgentKind) -> Option<&'static str> {
    match kind {
        AgentKind::Claude => Some("claude"),
        AgentKind::Codex => Some("codex"),
        AgentKind::Agy => Some("agy"),
        AgentKind::Human => Some("human"),
        AgentKind::Other => Some("other"),
        _ => None,
    }
}

fn agent_for(server: &ServerUrl, config: ureq::config::Config) -> ureq::Agent {
    #[cfg(unix)]
    if let Some(path) = server.socket_path() {
        return unix_http::agent(path, config);
    }
    #[cfg(not(unix))]
    let _ = server;
    ureq::Agent::with_parts(
        config,
        DefaultConnector::new().chain(wire::Watch),
        DefaultResolver::default(),
    )
}

/// Records whether an attempt began to write its request, which says whether a failed one
/// may have been applied. An error's kind can't say it: a name that doesn't resolve, a
/// refused certificate and a reset after the request all come as I/O errors. The record is
/// this thread's, since ureq connects and writes on the thread that sends the request.
pub(crate) mod wire {
    use std::cell::Cell;

    use ureq::Error;
    use ureq::unversioned::transport::{
        Buffers, ConnectionDetails, Connector, NextTimeout, Transport,
    };

    thread_local! {
        static WRITTEN: Cell<bool> = const { Cell::new(false) };
    }

    /// Starts an attempt's record.
    pub(super) fn forget() {
        WRITTEN.set(false);
    }

    /// Whether a write has begun since [`forget`].
    pub(super) fn written() -> bool {
        WRITTEN.get()
    }

    /// Records a write, before it is made: one that fails part-way may have sent enough. The
    /// helper's side of the CLI ([`crate::helper`]) records the one the helper says it makes.
    pub(crate) fn record() {
        WRITTEN.set(true);
    }

    /// The last connector of a chain: it watches the finished connection, TLS included,
    /// so a handshake's writes aren't taken for the request's.
    #[derive(Debug)]
    pub(super) struct Watch;

    impl<In: Transport> Connector<In> for Watch {
        type Out = Watched<In>;

        fn connect(
            &self,
            _: &ConnectionDetails<'_>,
            chained: Option<In>,
        ) -> Result<Option<Self::Out>, Error> {
            Ok(chained.map(Watched))
        }
    }

    #[derive(Debug)]
    pub(super) struct Watched<T>(T);

    impl<T: Transport> Transport for Watched<T> {
        fn buffers(&mut self) -> &mut dyn Buffers {
            self.0.buffers()
        }

        fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
            record();
            self.0.transmit_output(amount, timeout)
        }

        fn maybe_await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
            self.0.maybe_await_input(timeout)
        }

        fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
            self.0.await_input(timeout)
        }

        fn is_open(&mut self) -> bool {
            self.0.is_open()
        }

        fn is_tls(&self) -> bool {
            self.0.is_tls()
        }
    }
}

#[cfg(unix)]
pub(crate) mod unix_http {
    use std::io::{self, Read as _, Write as _};
    use std::net::Ipv4Addr;
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use socket2::{Domain, SockAddr, Socket, Type};
    use ureq::config::Config;
    use ureq::http::Uri;
    use ureq::unversioned::resolver::{ResolvedSocketAddrs, Resolver};
    use ureq::unversioned::transport::{
        Buffers, ConnectionDetails, Connector, LazyBuffers, NextTimeout, Transport,
    };
    use ureq::{Agent, Error};

    pub(super) fn agent(path: &Path, config: Config) -> Agent {
        Agent::with_parts(
            config,
            UnixConnector(path.to_owned()).chain(super::wire::Watch),
            UnixResolver,
        )
    }

    #[derive(Debug)]
    struct UnixResolver;

    impl Resolver for UnixResolver {
        fn resolve(
            &self,
            _: &Uri,
            _: &Config,
            _: NextTimeout,
        ) -> Result<ResolvedSocketAddrs, Error> {
            // ureq asks for at least one address. The Unix connector opens only its socket.
            let mut addresses = self.empty();
            addresses.push((Ipv4Addr::LOCALHOST, 80).into());
            Ok(addresses)
        }
    }

    #[derive(Debug)]
    struct UnixConnector(PathBuf);

    impl Connector for UnixConnector {
        type Out = UnixTransport;

        fn connect(
            &self,
            details: &ConnectionDetails<'_>,
            _: Option<()>,
        ) -> Result<Option<Self::Out>, Error> {
            let timeout = details.timeout;
            let address = SockAddr::unix(&self.0)?;
            let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
            let connected = match remaining(timeout)? {
                Some(wait) => socket.connect_timeout(&address, wait),
                None => socket.connect(&address),
            };
            connected.map_err(|error| io_error(error, timeout))?;
            // A non-blocking Unix connect can return WouldBlock for a full accept queue.
            // A writable socket after that does not guarantee an established connection.
            socket.peer_addr()?;
            let config = details.config;
            Ok(Some(UnixTransport {
                stream: socket.into(),
                buffers: LazyBuffers::new(config.input_buffer_size(), config.output_buffer_size()),
            }))
        }
    }

    #[derive(Debug)]
    struct UnixTransport {
        stream: UnixStream,
        buffers: LazyBuffers,
    }

    impl Transport for UnixTransport {
        fn buffers(&mut self) -> &mut dyn Buffers {
            &mut self.buffers
        }

        fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
            let timeout = timeout.for_write();
            self.stream.set_write_timeout(remaining(timeout)?)?;
            self.stream
                .write_all(&self.buffers.output()[..amount])
                .map_err(|error| io_error(error, timeout))
        }

        fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
            let timeout = timeout.for_read();
            let wait = remaining(timeout)?;
            let n = match self.stream.set_read_timeout(wait) {
                Ok(()) => self.stream.read(self.buffers.input_append_buf()),
                // macOS refuses the timeout of a Unix socket whose peer has closed, with
                // EINVAL, though what the peer sent is still to be read. That is no
                // transport failure: a retry would throw the answer away (#881).
                Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                    self.read_closed(error)
                }
                Err(error) => return Err(error.into()),
            }
            .map_err(|error| io_error(error, timeout))?;
            self.buffers.input_appended(n);
            Ok(n > 0)
        }

        fn is_open(&mut self) -> bool {
            // Open a fresh Unix connection so each request reaches the current listener.
            false
        }
    }

    impl UnixTransport {
        /// Reads what a closed peer left, or the end, without waiting. `refused` is the
        /// error of the timeout that couldn't be set: it is the error again if the read
        /// would wait, since then the peer hasn't closed and the timeout was refused for
        /// another reason.
        fn read_closed(&mut self, refused: io::Error) -> io::Result<usize> {
            self.stream.set_nonblocking(true)?;
            let read = self.stream.read(self.buffers.input_append_buf());
            self.stream.set_nonblocking(false)?;
            match read {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => Err(refused),
                read => read,
            }
        }
    }

    pub(crate) fn remaining(timeout: NextTimeout) -> Result<Option<Duration>, Error> {
        if timeout.after.is_zero() {
            return Err(Error::Timeout(timeout.reason));
        }
        Ok(timeout.not_zero().map(|duration| *duration))
    }

    pub(crate) fn io_error(error: io::Error, timeout: NextTimeout) -> Error {
        match error.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => Error::Timeout(timeout.reason),
            _ => Error::Io(error),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The transport of one end of a socket pair, with an input buffer of `size`.
        fn transport(stream: UnixStream, size: usize) -> UnixTransport {
            UnixTransport {
                stream,
                buffers: LazyBuffers::new(size, 64),
            }
        }

        /// Reads to the end, taking each chunk out of the buffer as ureq does.
        fn read_all(transport: &mut UnixTransport) -> Result<Vec<u8>, Error> {
            let mut all = Vec::new();
            while transport.await_input(NextTimeout::default())? {
                let input = transport.buffers.input();
                all.extend_from_slice(input);
                let taken = input.len();
                transport.buffers.input_consume(taken);
            }
            Ok(all)
        }

        /// A peer that answered and closed (#881): on macOS setting the read timeout of
        /// what is left fails with EINVAL, and the answer was lost.
        #[test]
        fn an_answer_is_read_though_the_peer_has_closed() {
            let (ours, theirs) = UnixStream::pair().unwrap();
            (&theirs).write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
            drop(theirs);
            let mut transport = transport(ours, 1024);
            assert_eq!(
                read_all(&mut transport).unwrap(),
                b"HTTP/1.1 200 OK\r\n\r\n"
            );
        }

        /// An answer that takes several reads keeps its tail too.
        #[test]
        fn an_answer_of_several_reads_is_read_to_its_end_though_the_peer_has_closed() {
            let (ours, theirs) = UnixStream::pair().unwrap();
            let answer: Vec<u8> = (0..=u8::MAX).cycle().take(1000).collect();
            (&theirs).write_all(&answer).unwrap();
            drop(theirs);
            let mut transport = transport(ours, 64);
            assert_eq!(read_all(&mut transport).unwrap(), answer);
        }

        /// A peer that is still there and silent is waited for, and times out.
        #[test]
        fn a_silent_open_peer_times_out() {
            let (ours, _theirs) = UnixStream::pair().unwrap();
            let mut transport = transport(ours, 64);
            let timeout = NextTimeout {
                after: ureq::unversioned::transport::time::Duration::from_millis(50),
                ..NextTimeout::default()
            };
            assert!(matches!(
                transport.await_input(timeout),
                Err(Error::Timeout(_))
            ));
        }
    }
}

/// Whether an attempt failed on the way, so that a retry may succeed. Anything else
/// (a malformed request, a refused redirect) fails the same way again.
const fn is_transport(e: &ureq::Error) -> bool {
    matches!(
        e,
        ureq::Error::Io(_)
            | ureq::Error::Timeout(_)
            | ureq::Error::HostNotFound
            | ureq::Error::ConnectionFailed
            | ureq::Error::Protocol(_)
    )
}

/// Whether `failure` is the deadline's own timeout: that of an attempt, or of its
/// resolving or connecting, that was `given` less than the `policy`'s time because a
/// deadline was near. That says time ran out, not why the server didn't answer. A timeout
/// after the full time is the server's silence, and is a cause.
fn cut_short(failure: &ureq::Error, given: Limits, policy: &Policy) -> bool {
    match failure {
        ureq::Error::Timeout(ureq::Timeout::Resolve | ureq::Timeout::Connect) => {
            given.connect < policy.connect
        }
        ureq::Error::Timeout(_) => given.whole < policy.attempt,
        _ => false,
    }
}

/// The failure to report when the deadline ends the retries: `failure`, the last one,
/// unless it was cut short and an earlier attempt failed for a reason of its own, which
/// is `cause`, the last such failure.
fn reported(cause: Option<ureq::Error>, failure: ureq::Error, cut: bool) -> ureq::Error {
    if cut {
        cause.unwrap_or(failure)
    } else {
        failure
    }
}

/// `base` jittered by half either way, so retries from many agents don't align.
fn jitter(base: Duration) -> Duration {
    let ms = u64::try_from(base.as_millis()).unwrap_or(u64::MAX);
    Duration::from_millis(fastrand::u64(ms / 2..=ms.saturating_add(ms / 2)))
}

/// A new idempotency key: 128 random bits as 32 lowercase hex digits.
///
/// # Errors
/// When the operating system has no randomness to give.
pub fn new_key() -> Result<IdempotencyKey, KeyError> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(KeyError::NoRandomness)?;
    IdempotencyKey::new(hex::encode(bytes)).map_err(KeyError::NotAKey)
}

/// Why no idempotency key could be made.
#[derive(Debug, thiserror::Error)]
pub enum KeyError {
    /// The operating system has no randomness to give.
    #[error("the operating system has no randomness")]
    NoRandomness(#[source] getrandom::Error),
    /// 32 hex digits aren't a valid key. They always are; this is a bug if it happens.
    #[error("32 hex digits aren't an idempotency key")]
    NotAKey(#[source] muster_core::IdError),
}

/// `?k=v&k=v` with both sides escaped, or nothing for no pairs.
fn query_string(pairs: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (i, (k, v)) in pairs.iter().enumerate() {
        out.push(if i == 0 { '?' } else { '&' });
        escape(k, &mut out);
        out.push('=');
        escape(v, &mut out);
    }
    out
}

/// Percent-encodes everything but RFC 3986's unreserved characters.
fn escape(s: &str, out: &mut String) {
    use core::fmt::Write as _;
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
}

/// Turns an answer into the value the caller wanted, or the error it ends in.
fn interpret<T: DeserializeOwned>(reply: &Reply) -> Result<T, ClientError> {
    check_versions(&reply.versions)?;
    if reply.succeeded() {
        // 204, and any success with nothing to say, is `null`: a `()`.
        return if reply.body.is_empty() {
            serde_json::from_value(serde_json::Value::Null)
        } else {
            serde_json::from_slice(&reply.body)
        }
        .map_err(|e| ResponseError::Unreadable(e).into());
    }
    error_reply(reply)
}

/// A busy answer to a write one of whose attempts got no answer: it refused only the last one.
fn may_have_committed(busy: Problem) -> Problem {
    let detail = format!(
        "{}. An earlier attempt of this command got no answer and may have committed: check \
         before sending it again",
        busy.detail()
    );
    let Ok(problem) = Problem::new(ExitCode::Busy, detail) else {
        return busy;
    };
    match busy.task() {
        Some(task) => problem.with_task(task.clone()),
        None => problem,
    }
}

fn error_reply<T>(reply: &Reply) -> Result<T, ClientError> {
    match serde_json::from_slice::<Problem>(&reply.body) {
        Ok(problem) => Err(ClientError::Server(problem)),
        Err(_) => Err(ClientError::Status(reply.status)),
    }
}

/// Refuses a server with a newer major API version, or one that no longer supports
/// this CLI (exit 7).
///
/// Both headers are required. `musterd` sends them on every response, problems and
/// refusals included (docs/cli-and-api.md, "Versions"), so an answer without one
/// isn't from a `musterd` this CLI can trust to be compatible: letting it through
/// would pass the check in exactly the case it is for.
fn check_versions(v: &Versions) -> Result<(), VersionError> {
    fn present<'a>(value: Option<&'a str>, header: &'static str) -> Result<&'a str, VersionError> {
        value.map(str::trim).ok_or(VersionError::Missing { header })
    }
    let api = present(v.api.as_deref(), HEADER_API_VERSION)?;
    let min = present(v.min_cli.as_deref(), HEADER_MIN_CLI_VERSION)?;
    let api: u16 = api.parse().map_err(|_| VersionError::Unreadable {
        header: HEADER_API_VERSION,
    })?;
    if api > API_VERSION {
        return Err(VersionError::ServerNewer { server: api });
    }
    let min = CliVersion::parse(min).ok_or(VersionError::Unreadable {
        header: HEADER_MIN_CLI_VERSION,
    })?;
    let ours = CliVersion::parse(CLI_VERSION).expect("CARGO_PKG_VERSION is a version");
    if min > ours {
        return Err(VersionError::CliTooOld {
            min: min.to_string(),
        });
    }
    Ok(())
}

/// Why an import failed, and what says whether it was applied all the same.
#[derive(Debug)]
pub(crate) struct ImportFailed {
    pub(crate) error: ClientError,
    /// An attempt may have been sent and got no answer (a stop cut it off, or the
    /// deadline passed), so it may have committed, however the call ended.
    pub(crate) cut_off: bool,
    /// The status of the answer this CLI couldn't use, when the call ended on one.
    pub(crate) status: Option<u16>,
}

/// Why a request failed.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The server answered with a problem.
    #[error("the server refused the request")]
    Server(Problem),
    /// No answer before the deadline.
    #[error("no answer from {server} within {deadline:?}")]
    Unreachable {
        /// The server.
        server: ServerUrl,
        /// The deadline.
        deadline: Duration,
        /// The last failure that wasn't the deadline's own timeout, or that timeout if
        /// nothing else failed.
        #[source]
        source: ureq::Error,
    },
    /// The server and this CLI can't work together.
    #[error(transparent)]
    Version(#[from] VersionError),
    /// The server's answer isn't one this CLI understands.
    #[error(transparent)]
    Response(#[from] ResponseError),
    /// An error status without a problem object.
    #[error("the server answered HTTP {0} without a problem object")]
    Status(u16),
    /// The request couldn't be made, for a reason a retry won't change.
    #[error("the request couldn't be made")]
    Request(#[source] ureq::Error),
    /// No idempotency key could be made.
    #[error("no idempotency key")]
    Key(#[source] KeyError),
    /// A streamed answer broke off before its end: the server cut it off, the connection
    /// dropped, or its time ran out ([`Client::stream_ndjson`]).
    #[error("the answer from {server} broke off")]
    Broken {
        /// The server.
        server: ServerUrl,
        /// What reading it failed with.
        #[source]
        source: io::Error,
    },
}

/// Why [`Client::stream_ndjson`] ended early.
#[derive(Debug, thiserror::Error)]
pub enum NdjsonError {
    /// The request or its answer failed.
    #[error(transparent)]
    Client(#[from] ClientError),
    /// The caller's handling of a line failed.
    #[error("a line couldn't be handed on")]
    Each(#[source] io::Error),
}

impl ClientError {
    /// The exit code: a problem's own, 6 for no answer, 7 for a version mismatch, and
    /// for an answer without a problem object, the status's meaning. 9 for the rest.
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::Server(p) => p.code(),
            Self::Unreachable { .. } | Self::Broken { .. } | Self::Status(502..=504) => {
                ExitCode::Unreachable
            }
            Self::Version(_) | Self::Status(426) => ExitCode::VersionMismatch,
            Self::Status(401 | 403) => ExitCode::Unauthorized,
            Self::Status(_) | Self::Response(_) | Self::Request(_) | Self::Key(_) => {
                ExitCode::Internal
            }
        }
    }
}

/// A version mismatch between this CLI and the server (exit 7).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VersionError {
    /// The server's API major version is newer than this CLI's.
    #[error("the server speaks API version {server}, newer than this CLI's {API_VERSION}")]
    ServerNewer {
        /// The server's.
        server: u16,
    },
    /// The server no longer supports this CLI.
    #[error("{}", cli_too_old(min, &CLI_VERSION))]
    CliTooOld {
        /// The oldest CLI the server supports.
        min: String,
    },
    /// The answer has no version header: it isn't from a `musterd`.
    #[error("the server's answer has no {header} header")]
    Missing {
        /// The header.
        header: &'static str,
    },
    /// A version header that isn't a version.
    #[error("the server's {header} header isn't a version")]
    Unreadable {
        /// The header.
        header: &'static str,
    },
}

/// A body that can't be encoded, or an answer that can't be decoded.
#[derive(Debug, thiserror::Error)]
pub enum ResponseError {
    /// The request body couldn't be written as JSON.
    #[error("the request body couldn't be encoded")]
    Unencodable(#[source] serde_json::Error),
    /// The answer says it is zstd and doesn't decompress.
    #[error("the server's compressed answer couldn't be read")]
    Undecompressible(#[source] std::io::Error),
    /// The answer is over 32 MiB once decompressed.
    #[error("the server's answer is over {MAX_ANSWER} bytes")]
    TooLarge,
    /// The answer isn't the type the operation returns.
    #[error("the server's answer isn't what the operation returns")]
    Unreadable(#[source] serde_json::Error),
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::RefCell;
    use core::fmt::Write as _;
    use std::collections::BTreeMap;
    use std::io::{BufRead, BufReader, ErrorKind, Write as _};
    use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use muster_testkit::net::RefusingPort;

    const TOKEN: &str = "machine-token-secret";

    /// One request, as the test server saw it.
    #[derive(Debug, Clone)]
    struct Seen {
        method: String,
        target: String,
        headers: BTreeMap<String, String>,
        body: Vec<u8>,
    }

    /// What the test server does with one connection.
    #[derive(Debug, Clone)]
    enum Act {
        /// Reads the request, then answers.
        Answer {
            status: u16,
            headers: Vec<(&'static str, String)>,
            body: String,
        },
        /// Reads the request, then answers 200 with this body and no version headers,
        /// as something other than `musterd` would.
        Unversioned(&'static str),
        /// Reads the request, then closes without a word: the answer was lost.
        Hang,
        /// Reads the request, then says nothing for this long.
        Stall(Duration),
        /// Reads the request, waits this long, then does the act: a slow store.
        After(Duration, Box<Self>),
        /// Reads the request, then answers 200 with this body in zstd.
        Zstd(&'static str),
        /// Reads the request, then answers 200 in chunks, each after `pause`, and ends the
        /// answer properly only if `end`: otherwise it closes the connection, as `musterd`
        /// cuts off an export whose page failed.
        Chunked {
            chunks: Vec<String>,
            pause: Duration,
            end: bool,
        },
        /// Reads the request, then answers 200 with these lines in zstd, flushed but with
        /// the frame never finished, and a `Content-Length` that matches: the HTTP answer
        /// is whole, its zstd stream cut off, as a proxy that ended a cut-off chunked
        /// answer cleanly would pass it on.
        ZstdUnfinished(&'static str),
    }

    fn ok(body: &str) -> Act {
        Act::Answer {
            status: 200,
            headers: Vec::new(),
            body: body.to_owned(),
        }
    }

    /// A server that does `script`, one act per connection, and records every request
    /// that arrived whole. A connection closed part-way through its request, as a client
    /// closes it when its deadline lands mid-send, is counted apart and recorded as
    /// nothing: it was no request, and has no headers to assert on.
    struct TestServer {
        addr: std::net::SocketAddr,
        url: ServerUrl,
        seen: Arc<Mutex<Vec<Seen>>>,
        partial: Arc<AtomicUsize>,
    }

    impl TestServer {
        fn start(script: Vec<Act>) -> Self {
            Self::on(TcpListener::bind("127.0.0.1:0").unwrap(), script)
        }

        /// As [`TestServer::start`], on a listener the caller has bound.
        fn on(listener: TcpListener, script: Vec<Act>) -> Self {
            Self::serving(listener, script, None)
        }

        /// As [`TestServer::start`], over TLS with a certificate for `127.0.0.1`, and the
        /// roots that trust the CA which signed it. Both are made here, for this server.
        fn start_tls(script: Vec<Act>) -> (Self, RootCerts) {
            let ca = test_ca();
            let key = rcgen::KeyPair::generate().unwrap();
            let cert = rcgen::CertificateParams::new(vec!["127.0.0.1".to_owned()])
                .unwrap()
                .signed_by(&key, &ca)
                .unwrap();
            // The post-quantum hybrid alone, so the handshake fails if the CLI stops offering it.
            let mut provider = rustls::crypto::aws_lc_rs::default_provider();
            provider.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768];
            let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert.der().clone()], key.into())
                .unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let server = Self::serving(listener, script, Some(Arc::new(config)));
            (server, trusting(&ca))
        }

        fn serving(
            listener: TcpListener,
            script: Vec<Act>,
            tls: Option<Arc<rustls::ServerConfig>>,
        ) -> Self {
            let addr = listener.local_addr().unwrap();
            let scheme = if tls.is_some() { "https" } else { "http" };
            let url = format!("{scheme}://{addr}").parse().unwrap();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let partial = Arc::new(AtomicUsize::new(0));
            let log = Arc::clone(&seen);
            let cut = Arc::clone(&partial);
            // One thread per connection, so a stalled one doesn't hold up the next. The
            // acts go to connections in the order they arrive; past the script, a
            // connection hangs up.
            std::thread::spawn(move || {
                for act in script.into_iter().chain(std::iter::repeat(Act::Hang)) {
                    let Ok((stream, _)) = listener.accept() else {
                        return;
                    };
                    let log = Arc::clone(&log);
                    let cut = Arc::clone(&cut);
                    let tls = tls.clone();
                    std::thread::spawn(move || {
                        let _ = match tls {
                            Some(config) => rustls::ServerConnection::new(config)
                                .map_err(std::io::Error::other)
                                .and_then(|connection| {
                                    let stream = rustls::StreamOwned::new(connection, stream);
                                    serve(stream, &act, &log, &cut)
                                }),
                            None => serve(stream, &act, &log, &cut),
                        };
                    });
                }
            });
            Self {
                addr,
                url,
                seen,
                partial,
            }
        }

        /// The requests that arrived whole, in the order they did.
        fn seen(&self) -> Vec<Seen> {
            self.seen.lock().unwrap().clone()
        }

        /// How many connections closed part-way through a request.
        fn partial(&self) -> usize {
            self.partial.load(Ordering::SeqCst)
        }
    }

    /// A CA and its key, made here.
    fn test_ca() -> rcgen::CertifiedIssuer<'static, rcgen::KeyPair> {
        let mut params = rcgen::CertificateParams::new(Vec::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let key = rcgen::KeyPair::generate().unwrap();
        rcgen::CertifiedIssuer::self_signed(params, key).unwrap()
    }

    /// Roots that hold `ca` and nothing else.
    fn trusting(ca: &rcgen::CertifiedIssuer<'_, rcgen::KeyPair>) -> RootCerts {
        let ca = ureq::tls::Certificate::from_der(ca.der()).to_owned();
        RootCerts::new_with_certs(&[ca])
    }

    /// One line of a request into `line`, which must end in `\n`: a line cut off by the
    /// end of the connection is no line.
    fn read_line(reader: &mut impl BufRead, line: &mut String) -> std::io::Result<()> {
        line.clear();
        reader.read_line(line)?;
        if line.ends_with('\n') {
            Ok(())
        } else {
            Err(std::io::ErrorKind::UnexpectedEof.into())
        }
    }

    /// One request, read whole: the request line, every header up to the blank line, and
    /// the body `content-length` gives.
    fn read_request(reader: &mut impl BufRead) -> std::io::Result<Seen> {
        let mut line = String::new();
        read_line(reader, &mut line)?;
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_owned();
        let target = parts.next().unwrap_or_default().to_owned();
        let mut headers = BTreeMap::new();
        loop {
            read_line(reader, &mut line)?;
            let l = line.trim_end();
            if l.is_empty() {
                break;
            }
            if let Some((k, v)) = l.split_once(':') {
                headers.insert(k.to_ascii_lowercase(), v.trim().to_owned());
            }
        }
        let len = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut body = vec![0; len];
        reader.read_exact(&mut body)?;
        Ok(Seen {
            method,
            target,
            headers,
            body,
        })
    }

    fn serve(
        mut stream: impl Read + std::io::Write,
        act: &Act,
        log: &Mutex<Vec<Seen>>,
        partial: &AtomicUsize,
    ) -> std::io::Result<()> {
        let mut reader = BufReader::new(&mut stream);
        match read_request(&mut reader) {
            Ok(seen) => log.lock().unwrap().push(seen),
            Err(e) => {
                partial.fetch_add(1, Ordering::SeqCst);
                return Err(e);
            }
        }
        respond(&mut stream, act)?;
        // A TLS stream may still hold part of the answer.
        stream.flush()
    }

    fn respond(mut out: impl std::io::Write, act: &Act) -> std::io::Result<()> {
        match act {
            Act::Hang => Ok(()),
            Act::Stall(d) => {
                std::thread::sleep(*d);
                Ok(())
            }
            Act::After(d, then) => {
                std::thread::sleep(*d);
                respond(out, then)
            }
            Act::Zstd(body) => {
                let body = zstd::bulk::compress(body.as_bytes(), 0)?;
                write!(
                    out,
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\
                     Content-Encoding: zstd\r\n{HEADER_API_VERSION}: {API_VERSION}\r\n\
                     {HEADER_MIN_CLI_VERSION}: {CLI_VERSION}\r\n\r\n",
                    body.len()
                )?;
                out.write_all(&body)
            }
            Act::ZstdUnfinished(lines) => {
                let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 0)?;
                encoder.write_all(lines.as_bytes())?;
                encoder.flush()?;
                let body = encoder.get_ref().clone();
                write!(
                    out,
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\
                     Content-Encoding: zstd\r\n{HEADER_API_VERSION}: {API_VERSION}\r\n\
                     {HEADER_MIN_CLI_VERSION}: {CLI_VERSION}\r\n\r\n",
                    body.len()
                )?;
                out.write_all(&body)
            }
            Act::Chunked { chunks, pause, end } => {
                write!(
                    out,
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\
                     {HEADER_API_VERSION}: {API_VERSION}\r\n\
                     {HEADER_MIN_CLI_VERSION}: {CLI_VERSION}\r\n\r\n"
                )?;
                for chunk in chunks {
                    std::thread::sleep(*pause);
                    write!(out, "{:x}\r\n{chunk}\r\n", chunk.len())?;
                    out.flush()?;
                }
                if *end {
                    out.write_all(b"0\r\n\r\n")?;
                }
                Ok(())
            }
            Act::Unversioned(body) => write!(
                out,
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
            Act::Answer {
                status,
                headers,
                body,
            } => {
                let mut head = format!(
                    "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n",
                    body.len()
                );
                // `musterd`'s version headers, which every response carries.
                let _ = write!(
                    head,
                    "{HEADER_API_VERSION}: {API_VERSION}\r\n{HEADER_MIN_CLI_VERSION}: {CLI_VERSION}\r\n"
                );
                for (k, v) in headers {
                    let _ = write!(head, "{k}: {v}\r\n");
                }
                head.push_str("\r\n");
                out.write_all(head.as_bytes())?;
                out.write_all(body.as_bytes())
            }
        }
    }

    /// For a test of the deadline itself: short, so it ends in a second.
    fn fast() -> Policy {
        Policy {
            attempt: Duration::from_millis(250),
            connect: Duration::from_millis(250),
            deadline: Duration::from_millis(900),
            unreachable: Duration::from_millis(900),
            backoff: Duration::from_millis(20),
            busy_retries: 2,
            busy_pause: Duration::from_millis(20),
        }
    }

    /// For a test of what the client does with an answer, or with a connection closed
    /// without one: no attempt's timer can run out before the test server answers.
    ///
    /// The test server answers from a thread of its own, so on a loaded host an answer can
    /// take longer than [`fast`]'s 250 ms to come. The client then rightly takes the attempt
    /// for lost and sends the request again, the script's next act answers it, and the
    /// test sees two requests and the wrong answer: under load, 12 tests failed that
    /// way. They test the answer, not the timer; the 10 seconds only end a test whose
    /// server never answers.
    fn patient() -> Policy {
        Policy {
            attempt: Duration::from_secs(10),
            connect: Duration::from_secs(10),
            deadline: Duration::from_secs(10),
            unreachable: Duration::from_secs(10),
            backoff: Duration::from_millis(20),
            busy_retries: 2,
            busy_pause: Duration::from_millis(20),
        }
    }

    fn client(server: &TestServer) -> Client {
        client_with(server, patient())
    }

    fn client_with(server: &TestServer, policy: Policy) -> Client {
        Client::with_policy(
            server.url.clone(),
            MachineToken::from_text_for_test(TOKEN),
            "mac:w-build-3".parse().unwrap(),
            None,
            policy,
        )
    }

    fn value(v: &serde_json::Value) -> String {
        v.to_string()
    }

    #[cfg(unix)]
    #[test]
    fn unix_socket_http_sends_the_token_and_reads_the_response() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let path = dir.path().join("muster.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let seen = read_request(&mut BufReader::new(&stream)).unwrap();
            respond(stream, &ok(r#"{"ok":true}"#)).unwrap();
            seen
        });
        let client = Client::with_policy(
            path.to_str().unwrap().parse().unwrap(),
            MachineToken::from_text_for_test(TOKEN),
            "mac:human".parse().unwrap(),
            None,
            patient(),
        );
        let reply: serde_json::Value = client.read("/status", &[]).unwrap();
        assert_eq!(reply, serde_json::json!({"ok": true}));
        let seen = server.join().unwrap();
        assert_eq!(seen.target, "/v1/status");
        assert_eq!(seen.headers["authorization"], format!("Bearer {TOKEN}"));
    }

    #[cfg(unix)]
    #[test]
    fn a_request_written_to_a_unix_socket_and_not_answered_is_cut_off() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let path = dir.path().join("muster.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        // It takes the request and closes without an answer, then tells the retry that the
        // database is unavailable, which ends the import at once: no timer is waited for.
        let problem = Problem::new(ExitCode::Unreachable, "database unavailable").unwrap();
        let unavailable = Act::Answer {
            status: problem.status(),
            headers: vec![("Content-Type", "application/problem+json".into())],
            body: serde_json::to_string(&problem).unwrap(),
        };
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for act in [Act::Hang, unavailable] {
                let (stream, _) = listener.accept().unwrap();
                serve(&stream, &act, &log, &AtomicUsize::new(0)).unwrap();
            }
        });
        let client = Client::with_policy(
            path.to_str().unwrap().parse().unwrap(),
            MachineToken::from_text_for_test(TOKEN),
            "mac:human".parse().unwrap(),
            None,
            patient(),
        );
        let failed = client
            .import(ImportFormat::Muster, None, b"{}\n".to_vec())
            .unwrap_err();
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert!(failed.cut_off, "{:?}", failed.error);
        assert_eq!(failed.status, Some(503));
        assert_eq!(failed.error.exit_code(), ExitCode::Unreachable);
    }

    #[test]
    fn https_sends_the_token_and_reads_the_response() {
        let (server, ca) = TestServer::start_tls(vec![ok(r#"{"ok":true}"#)]);
        let trusting_client = |roots| {
            Client::with_roots(
                server.url.clone(),
                MachineToken::from_text_for_test(TOKEN),
                "mac:human".parse().unwrap(),
                None,
                patient(),
                roots,
            )
        };
        let reply: serde_json::Value = trusting_client(ca).read("/status", &[]).unwrap();
        assert_eq!(reply, serde_json::json!({"ok": true}));
        let seen = server.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].target, "/v1/status");
        assert_eq!(seen[0].headers["authorization"], format!("Bearer {TOKEN}"));

        // A client that trusts another CA refuses the certificate, and sends nothing. Not
        // one with the system's roots: a system with none fails before it sees one.
        let other = trusting_client(trusting(&test_ca()));
        let request = Prepared {
            content_type: "application/json",
            method: Method::Get,
            uri: format!("{}/v1/status", other.origin()),
            accept: "application/json",
            body: None,
            key: None,
        };
        let limits = other.policy.limits(false, Duration::ZERO);
        let error = other.attempt(&request, None, limits).unwrap_err();
        let cause = match &error {
            ureq::Error::Io(e) => e.get_ref().and_then(|e| e.downcast_ref()),
            _ => None,
        };
        assert!(
            matches!(cause, Some(rustls::Error::InvalidCertificate(_))),
            "{error:?}"
        );
        assert_eq!(server.seen().len(), 1);

        // The CLI's own client checks certificates, against the system's roots.
        let own = client(&server);
        let tls = own.agent.config().tls_config();
        assert!(matches!(tls.root_certs(), RootCerts::PlatformVerifier));
        assert!(!tls.disable_verification());
    }

    #[test]
    fn a_read_names_the_agent_and_the_machine_and_sends_no_key() {
        let server = TestServer::start(vec![ok(r#"{"a":1}"#)]);
        let c = Client::with_policy(
            server.url.clone(),
            MachineToken::from_text_for_test(TOKEN),
            "mac:w-build-3".parse().unwrap(),
            Some(AgentKind::Claude),
            patient(),
        )
        .with_launch(Launch {
            launcher: Some("rex-agent".into()),
            run: Some("w-build-3".into()),
            orchestrator: Some("debian:orch".parse().unwrap()),
        });
        let got: serde_json::Value = c
            .read("/ready", &[("label", "a b&c"), ("limit", "20")])
            .unwrap();
        assert_eq!(value(&got), r#"{"a":1}"#);
        let seen = server.seen();
        assert_eq!(seen.len(), 1);
        let s = &seen[0];
        assert_eq!(
            (s.method.as_str(), s.target.as_str()),
            ("GET", "/v1/ready?label=a%20b%26c&limit=20")
        );
        let h = |k: &str| s.headers.get(k).map(String::as_str);
        assert_eq!(h("authorization"), Some("Bearer machine-token-secret"));
        assert_eq!(h("muster-agent"), Some("mac:w-build-3"));
        assert_eq!(h("muster-agent-kind"), Some("claude"));
        assert_eq!(h("muster-agent-launcher"), Some("rex-agent"));
        assert_eq!(h("muster-agent-run"), Some("w-build-3"));
        assert_eq!(h("muster-agent-orchestrator"), Some("debian:orch"));
        assert_eq!(h("muster-cli-version"), Some(CLI_VERSION));
        assert_eq!(h("idempotency-key"), None);
    }

    #[test]
    fn a_passive_client_marks_its_reads_passive_and_never_a_write() {
        let server = TestServer::start(vec![ok(r#"{"a":1}"#), ok(r#"{"ok":true}"#)]);
        let c = Client::with_policy(
            server.url.clone(),
            MachineToken::from_text_for_test(TOKEN),
            "mac:human".parse().unwrap(),
            Some(AgentKind::Human),
            patient(),
        )
        .with_reads(Reads::Passive);
        let _: serde_json::Value = c.read("/push", &[]).unwrap();
        let _: serde_json::Value = c
            .write(Method::Post, "/push", &serde_json::json!({"target": "rex"}))
            .unwrap();
        let seen = server.seen();
        assert_eq!(seen.len(), 2);
        let passive = |i: usize| seen[i].headers.get("muster-agent-passive").cloned();
        assert_eq!(passive(0).as_deref(), Some("true"));
        assert_eq!(passive(1), None, "a write is never passive");
        // A client is recorded unless it says otherwise.
        let server = TestServer::start(vec![ok(r#"{"a":1}"#)]);
        let _: serde_json::Value = client(&server).read("/push", &[]).unwrap();
        assert_eq!(server.seen()[0].headers.get("muster-agent-passive"), None);
    }

    #[test]
    fn a_write_carries_a_quoted_key_and_its_json_body() {
        let server = TestServer::start(vec![ok(r#"{"ok":true}"#)]);
        let got: serde_json::Value = client(&server)
            .write(
                Method::Post,
                "/tasks/uwb-1/notes",
                &serde_json::json!({"text": "hi"}),
            )
            .unwrap();
        assert_eq!(got["ok"], true);
        let s = &server.seen()[0];
        assert_eq!(
            (s.method.as_str(), s.target.as_str()),
            ("POST", "/v1/tasks/uwb-1/notes")
        );
        assert_eq!(s.headers["content-type"], "application/json");
        assert_eq!(s.body, br#"{"text":"hi"}"#);
        let key = &s.headers["idempotency-key"];
        let inner = key
            .strip_prefix('"')
            .and_then(|k| k.strip_suffix('"'))
            .unwrap();
        assert!(
            inner.len() == 32
                && inner
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "{key}"
        );
    }

    #[test]
    fn every_request_asks_for_zstd_and_reads_a_zstd_answer() {
        let server = TestServer::start(vec![
            Act::Zstd(r#"{"a":1}"#),
            Act::Zstd("{\"a\":1}\n{\"a\":2}\n"),
        ]);
        let c = client(&server);
        let got: serde_json::Value = c.read("/ready", &[]).unwrap();
        assert_eq!(value(&got), r#"{"a":1}"#);
        let mut lines = Vec::new();
        c.stream_ndjson::<serde_json::Value>("/export", &[], |line| {
            lines.push(line.to_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!(lines, [r#"{"a":1}"#, r#"{"a":2}"#]);
        for s in server.seen() {
            assert_eq!(s.headers["accept-encoding"], "zstd");
        }
    }

    /// Every line [`Client::stream_ndjson`] hands over, and how it ended.
    fn streamed(c: &Client) -> (Vec<String>, Result<(), NdjsonError>) {
        let mut lines = Vec::new();
        let end = c.stream_ndjson::<serde_json::Value>("/export", &[], |line| {
            lines.push(line.to_owned());
            Ok(())
        });
        (lines, end)
    }

    #[test]
    fn a_streamed_answer_outlasts_the_request_deadline_and_the_answer_cap() {
        // 34 chunks of 1 MiB of lines, 40 ms apart: 34 MiB in 1.36 s, against a deadline of
        // 0.9 s and the 32 MiB cap of an answer read whole.
        let line = format!("{{\"a\":\"{}\"}}\n", "x".repeat(1017));
        assert_eq!(line.len(), 1026);
        let chunk = line.repeat(1022);
        let server = TestServer::start(vec![Act::Chunked {
            chunks: vec![chunk; 34],
            pause: Duration::from_millis(40),
            end: true,
        }]);
        let (lines, end) = streamed(&client_with(&server, fast()));
        end.unwrap();
        assert_eq!(lines.len(), 34 * 1022);
        assert!(lines.iter().all(|l| l.len() == 1025));
        assert_eq!(server.seen().len(), 1);
    }

    #[test]
    fn a_streamed_answer_that_breaks_off_is_exit_6_after_the_lines_it_had() {
        let server = TestServer::start(vec![Act::Chunked {
            chunks: vec!["{\"a\":1}\n".to_owned(), "{\"a\":2}\n".to_owned()],
            pause: Duration::ZERO,
            end: false,
        }]);
        let (lines, end) = streamed(&client(&server));
        assert_eq!(lines, [r#"{"a":1}"#, r#"{"a":2}"#]);
        let Err(NdjsonError::Client(e)) = end else {
            panic!("{end:?}");
        };
        assert!(matches!(e, ClientError::Broken { .. }), "{e:?}");
        assert_eq!(e.exit_code(), ExitCode::Unreachable);
        // Never sent again: its lines were already handed on.
        assert_eq!(server.seen().len(), 1);
    }

    #[test]
    fn a_streamed_zstd_answer_whose_frame_never_ends_is_broken_not_whole() {
        let server = TestServer::start(vec![Act::ZstdUnfinished("{\"a\":1}\n{\"a\":2}\n")]);
        let (lines, end) = streamed(&client(&server));
        assert_eq!(lines, [r#"{"a":1}"#, r#"{"a":2}"#]);
        let Err(NdjsonError::Client(e)) = end else {
            panic!("an unfinished zstd frame must not pass for a whole answer: {end:?}");
        };
        assert_eq!(e.exit_code(), ExitCode::Unreachable, "{e:?}");
        assert_eq!(server.seen().len(), 1);
    }

    #[test]
    fn a_streamed_request_is_retried_until_its_answer_starts_and_a_problem_is_an_error() {
        let busy = Act::Answer {
            status: 503,
            headers: Vec::new(),
            body: serde_json::to_string(
                &Problem::new(ExitCode::Unreachable, "the database is down").unwrap(),
            )
            .unwrap(),
        };
        let server = TestServer::start(vec![Act::Hang, busy]);
        let (lines, end) = streamed(&client(&server));
        assert_eq!(lines, Vec::<String>::new());
        let Err(NdjsonError::Client(e)) = end else {
            panic!("{end:?}");
        };
        assert!(matches!(e, ClientError::Server(_)), "{e:?}");
        assert_eq!(e.exit_code(), ExitCode::Unreachable);
        assert_eq!(server.seen().len(), 2);

        // A line over the cap is refused, not held.
        let over = format!("\"{}\"\n", "a".repeat(usize::try_from(MAX_ANSWER).unwrap()));
        let server = TestServer::start(vec![Act::Chunked {
            chunks: vec![over],
            pause: Duration::ZERO,
            end: true,
        }]);
        let (lines, end) = streamed(&client(&server));
        assert_eq!(lines, Vec::<String>::new());
        assert!(
            matches!(
                end,
                Err(NdjsonError::Client(ClientError::Response(
                    ResponseError::TooLarge
                )))
            ),
            "{end:?}"
        );
    }

    #[test]
    fn a_zstd_answer_is_capped_at_10_mib_once_decompressed() {
        let length = usize::try_from(MAX_ANSWER).unwrap();
        // A JSON string of exactly the cap is read; one byte more is refused, though both
        // arrive as a few hundred bytes.
        let at_cap: &'static str = format!("\"{}\"", "a".repeat(length - 2)).leak();
        let over: &'static str = format!("\"{}\"", "a".repeat(length - 1)).leak();
        let server = TestServer::start(vec![Act::Zstd(at_cap), Act::Zstd(over)]);
        let c = client(&server);
        let got: serde_json::Value = c.read("/ready", &[]).unwrap();
        assert_eq!(got.as_str().map(str::len), Some(length - 2));
        let e = c.read::<serde_json::Value>("/ready", &[]).unwrap_err();
        assert!(
            matches!(e, ClientError::Response(ResponseError::TooLarge)),
            "{e}"
        );
    }

    /// A body that is `length` bytes of JSON.
    fn body_of(length: usize) -> serde_json::Value {
        let body = serde_json::json!({"t": "a".repeat(length - r#"{"t":""}"#.len())});
        assert_eq!(body.to_string().len(), length);
        body
    }

    #[test]
    fn import_sends_zstd_ndjson_under_the_same_key_on_retry() {
        let server = TestServer::start(vec![Act::Hang, ok(r#"{"tasks":2,"links":1,"notes":1}"#)]);
        let body = include_bytes!("../../../tests/golden/export.jsonl");
        let report = client(&server)
            .import(ImportFormat::Muster, None, body.to_vec())
            .unwrap();
        assert_eq!(report.tasks, 2);
        let seen = server.seen();
        assert_eq!(seen.len(), 2);
        for s in &seen {
            assert_eq!(s.target, "/v1/import?from=muster");
            assert_eq!(s.headers["content-type"], "application/x-ndjson");
            assert_eq!(s.headers["content-encoding"], "zstd");
            assert_eq!(
                s.headers["idempotency-key"],
                seen[0].headers["idempotency-key"]
            );
            assert_eq!(
                zstd::stream::decode_all(&s.body[..]).unwrap(),
                body.as_slice()
            );
        }
    }

    #[test]
    fn a_failed_import_says_whether_an_earlier_attempt_was_cut_off() {
        let body = include_bytes!("../../../tests/golden/export.jsonl");
        let server = TestServer::start(vec![answered_busy()]);
        let failed = client(&server)
            .import(ImportFormat::Muster, None, body.to_vec())
            .unwrap_err();
        assert_eq!(failed.error.exit_code(), ExitCode::Busy);
        assert!(!failed.cut_off);

        let server = TestServer::start(vec![Act::Hang, answered_busy()]);
        let failed = client(&server)
            .import(ImportFormat::Muster, None, body.to_vec())
            .unwrap_err();
        assert_eq!(failed.error.exit_code(), ExitCode::Busy);
        assert!(failed.cut_off);
        assert_eq!(server.seen().len(), 2);

        assert_eq!(failed.status, Some(503));

        // A file small enough to be sent uncompressed.
        let server = TestServer::start(vec![Act::Hang, answered_busy()]);
        let failed = client(&server)
            .import(ImportFormat::Muster, None, b"{}\n".to_vec())
            .unwrap_err();
        assert!(failed.cut_off);
    }

    #[test]
    fn a_failed_import_says_whether_it_ended_on_a_success_answer() {
        let not_zstd = Act::Answer {
            status: 200,
            headers: vec![("Content-Encoding", "zstd".into())],
            body: "not zstd".to_owned(),
        };
        for (act, code, status) in [
            (ok("not a report"), ExitCode::Internal, 200),
            (ok(""), ExitCode::Internal, 200),
            (not_zstd, ExitCode::Internal, 200),
            (Act::Unversioned("{}"), ExitCode::VersionMismatch, 200),
            (answered_busy(), ExitCode::Busy, 503),
        ] {
            let server = TestServer::start(vec![act.clone()]);
            let failed = client(&server)
                .import(ImportFormat::Muster, None, b"{}\n".to_vec())
                .unwrap_err();
            assert_eq!(failed.error.exit_code(), code, "{act:?}");
            assert_eq!(failed.status, Some(status), "{act:?}");
            assert!(!failed.cut_off, "{act:?}");
        }
    }

    #[test]
    fn a_refused_connection_after_a_cut_off_attempt_leaves_it_cut_off() {
        let server = TestServer::start(vec![]);
        let mut attempts = 0;
        let mut cut_off = false;
        client(&server)
            .retrying_with(&mut cut_off, |_| {
                attempts += 1;
                match attempts {
                    1 => {
                        wire::record();
                        Err(ureq::Error::Io(ErrorKind::ConnectionReset.into()))
                    }
                    2 => Err(ureq::Error::Io(ErrorKind::ConnectionRefused.into())),
                    _ => Ok(()),
                }
            })
            .unwrap();
        assert!(cut_off);
    }

    #[test]
    fn only_a_body_over_1_kib_is_sent_compressed() {
        let server = TestServer::start(vec![ok("{}"), ok("{}")]);
        let c = client(&server);
        for length in [1024, 1025] {
            let _: serde_json::Value = c.write(Method::Post, "/tasks", &body_of(length)).unwrap();
        }
        let seen = server.seen();
        assert!(!seen[0].headers.contains_key("content-encoding"));
        assert_eq!(seen[0].body, body_of(1024).to_string().into_bytes());
        assert_eq!(seen[1].headers["content-encoding"], "zstd");
        assert_eq!(seen[1].headers["content-type"], "application/json");
        assert!(seen[1].body.len() < 100, "{} bytes", seen[1].body.len());
        assert_eq!(
            zstd::stream::decode_all(&seen[1].body[..]).unwrap(),
            body_of(1025).to_string().into_bytes()
        );
    }

    #[test]
    fn a_body_that_carries_a_claim_token_is_never_compressed() {
        let token = || muster_core::ClaimToken::from_hex("c".repeat(64)).unwrap();
        let long = || "word ".repeat(1000);
        let close = |token, force| muster_api::CloseBody {
            duplicate_of: None,
            token,
            force,
            outcome: muster_core::Outcome::Done,
            report: Some(long()),
        };
        let held = [
            serde_json::to_value(close(Some(token()), false)).unwrap(),
            serde_json::to_value(muster_api::ReleaseBody {
                token: token(),
                note: Some(long()),
                note_kind: muster_core::NoteKind::Progress,
            })
            .unwrap(),
            serde_json::to_value(muster_api::BlockBody {
                token: Some(token()),
                force: false,
                on: muster_core::BlockedOn::Person,
                reason: long(),
            })
            .unwrap(),
        ];
        let server = TestServer::start(vec![ok("{}"); 4]);
        let c = client(&server);
        for body in &held {
            let _: serde_json::Value = c.write(Method::Post, "/tasks/uwb-1/x", body).unwrap();
        }
        // The same close forced, so with `"token": null`, carries none.
        let _: serde_json::Value = c
            .write(Method::Post, "/tasks/uwb-1/close", &close(None, true))
            .unwrap();
        let seen = server.seen();
        for (s, body) in seen.iter().zip(&held) {
            assert!(body.to_string().len() > COMPRESS_OVER);
            assert!(!s.headers.contains_key("content-encoding"), "{body}");
            assert_eq!(s.body, body.to_string().into_bytes());
        }
        assert_eq!(seen[3].headers["content-encoding"], "zstd");
    }

    fn unsupported_encoding() -> Act {
        Act::Answer {
            status: 415,
            headers: Vec::new(),
            body: serde_json::to_string(&Problem::unsupported_encoding("no zstd here")).unwrap(),
        }
    }

    #[test]
    fn after_a_415_the_request_goes_once_more_uncompressed_and_so_do_later_ones() {
        let server = TestServer::start(vec![unsupported_encoding(), ok("{}"), ok("{}")]);
        let c = client(&server);
        let body = body_of(4096);
        for _ in 0..2 {
            let _: serde_json::Value = c.write(Method::Post, "/tasks", &body).unwrap();
        }
        let seen = server.seen();
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[0].headers["content-encoding"], "zstd");
        for s in &seen[1..] {
            assert!(!s.headers.contains_key("content-encoding"));
            assert_eq!(s.body, body.to_string().into_bytes());
        }
        // The retry is the same write, under the same key; the next write is another.
        assert_eq!(
            seen[0].headers["idempotency-key"],
            seen[1].headers["idempotency-key"]
        );
        assert_ne!(
            seen[1].headers["idempotency-key"],
            seen[2].headers["idempotency-key"]
        );
    }

    #[test]
    fn a_415_is_retried_only_once_and_only_for_a_compressed_body() {
        for (length, requests) in [(4096, 2), (100, 1)] {
            let server = TestServer::start(vec![
                unsupported_encoding(),
                unsupported_encoding(),
                ok("{}"),
            ]);
            let e = client(&server)
                .write::<_, serde_json::Value>(Method::Post, "/tasks", &body_of(length))
                .unwrap_err();
            assert!(matches!(e, ClientError::Server(_)), "{e}");
            assert_eq!(e.exit_code(), ExitCode::BadInput);
            assert_eq!(server.seen().len(), requests, "{length}");
        }
    }

    #[test]
    fn a_write_without_a_body_still_carries_a_key() {
        let server = TestServer::start(vec![Act::Answer {
            status: 204,
            headers: Vec::new(),
            body: String::new(),
        }]);
        client(&server)
            .write_empty::<()>(Method::Delete, "/tasks/uwb-1/links/blocks/uwb-2")
            .unwrap();
        let s = &server.seen()[0];
        assert_eq!(s.method, "DELETE");
        assert!(s.headers.contains_key("idempotency-key"));
        assert!(!s.headers.contains_key("content-type"));
    }

    #[test]
    fn a_write_without_a_body_can_name_its_target_in_the_query() {
        let server = TestServer::start(vec![
            Act::Hang,
            Act::Answer {
                status: 204,
                headers: Vec::new(),
                body: String::new(),
            },
        ]);
        client(&server)
            .write_empty_with_query::<()>(
                Method::Delete,
                "/subscriptions/mac:orch-ad",
                &[("project", "uwb")],
            )
            .unwrap();
        let seen = server.seen();
        assert_eq!(seen.len(), 2);
        for s in &seen {
            assert_eq!(
                (s.method.as_str(), s.target.as_str()),
                ("DELETE", "/v1/subscriptions/mac:orch-ad?project=uwb")
            );
            assert!(!s.headers.contains_key("content-type"));
        }
        // The retry is the same request under the same key.
        assert_eq!(
            seen[0].headers["idempotency-key"],
            seen[1].headers["idempotency-key"]
        );
    }

    #[test]
    fn a_lost_answer_is_retried_with_the_same_key_and_the_same_request() {
        let server = TestServer::start(vec![Act::Hang, Act::Hang, ok("{}")]);
        let _: serde_json::Value = client(&server)
            .write(
                Method::Post,
                "/tasks/uwb-1/claim",
                &serde_json::json!({"lease": "15m"}),
            )
            .unwrap();
        let seen = server.seen();
        // The stimulus really arrived, three times, and every time as the same request.
        assert_eq!(seen.len(), 3);
        let key = &seen[0].headers["idempotency-key"];
        for s in &seen {
            assert_eq!(&s.headers["idempotency-key"], key);
            assert_eq!(s.body, seen[0].body);
            assert_eq!((&s.method, &s.target), (&seen[0].method, &seen[0].target));
        }
    }

    #[test]
    fn a_timeout_is_retried_with_the_same_key() {
        // The first attempt times out, whatever the host's load: the server says nothing
        // for far longer than an attempt. Every later connection is answered, and an attempt
        // that a loaded host makes time out too is retried in its turn, so the test needs
        // no answer to come within 250 ms; only the deadline is long.
        let stall = Act::Stall(Duration::from_secs(30));
        let server = TestServer::start(
            std::iter::once(stall)
                .chain(std::iter::repeat_n(ok("{}"), 16))
                .collect(),
        );
        let policy = Policy {
            deadline: Duration::from_secs(10),
            ..fast()
        };
        let _: serde_json::Value = client_with(&server, policy)
            .write(Method::Post, "/tasks/uwb-1/close", &serde_json::json!({}))
            .unwrap();
        let seen = server.seen();
        assert!(seen.len() >= 2, "{} requests", seen.len());
        for s in &seen {
            assert_eq!(
                s.headers["idempotency-key"],
                seen[0].headers["idempotency-key"]
            );
        }
    }

    #[test]
    fn two_writes_take_two_keys() {
        let server = TestServer::start(vec![ok("{}"), ok("{}")]);
        let c = client(&server);
        for _ in 0..2 {
            let _: serde_json::Value = c
                .write(Method::Post, "/tasks", &serde_json::json!({}))
                .unwrap();
        }
        let seen = server.seen();
        assert_ne!(
            seen[0].headers["idempotency-key"],
            seen[1].headers["idempotency-key"]
        );
    }

    #[test]
    fn the_test_server_records_only_requests_that_arrived_whole() {
        // A client that gives up part-way through a request, as one does at its deadline,
        // closes the connection after a part of it: nothing, the request line and some
        // headers, or the headers and part of the body.
        let server = TestServer::start(vec![Act::Hang, Act::Hang, Act::Hang, ok("{}")]);
        for part in [
            "",
            "POST /v1/tasks HTTP/1.1\r\nhost: x\r\n",
            "POST /v1/tasks HTTP/1.1\r\ncontent-length: 10\r\nidempotency-key: k\r\n\r\n{}",
        ] {
            let mut stream = TcpStream::connect(server.addr).unwrap();
            stream.write_all(part.as_bytes()).unwrap();
            drop(stream);
        }
        // Each is counted once its connection ends.
        let start = Instant::now();
        while server.partial() < 3 && start.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(server.partial(), 3);
        let _: serde_json::Value = client(&server)
            .write(Method::Post, "/tasks", &serde_json::json!({}))
            .unwrap();
        // Only the client's own request is recorded, whole.
        let seen = server.seen();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(
            (seen[0].method.as_str(), seen[0].target.as_str()),
            ("POST", "/v1/tasks")
        );
        assert!(seen[0].headers.contains_key("idempotency-key"));
        assert_eq!(seen[0].body, b"{}");
    }

    #[test]
    fn a_server_that_never_answers_is_unreachable_at_the_deadline_after_retries() {
        // Each attempt is over at once, so a loaded machine makes three of them in 3 s too.
        let server = TestServer::start(vec![Act::Hang]);
        let policy = Policy {
            deadline: Duration::from_secs(3),
            unreachable: Duration::from_secs(3),
            ..fast()
        };
        let start = Instant::now();
        let e = client_with(&server, policy)
            .write::<_, serde_json::Value>(Method::Post, "/tasks", &serde_json::json!({}))
            .unwrap_err();
        let took = start.elapsed();
        assert!(matches!(e, ClientError::Unreachable { .. }), "{e}");
        assert_eq!(e.exit_code(), ExitCode::Unreachable);
        // It ends at the deadline it names, and not before it, less the last pause.
        assert!(e.to_string().contains("within 3s"), "{e}");
        assert!(took >= Duration::from_millis(2900), "{took:?}");
        let seen = server.seen();
        assert!(seen.len() >= 3, "{} attempts", seen.len());
        assert!(
            seen.iter()
                .all(|s| s.headers["idempotency-key"] == seen[0].headers["idempotency-key"])
        );
    }

    #[test]
    fn the_default_attempt_outlasts_the_stores_budget_and_the_deadline_holds_two() {
        let p = Policy::default();
        // The store gives a call 2 s (docs/concurrency.md); an attempt must outlast it
        // and the network, so a claim it would finish in 1 to 2 s isn't abandoned.
        assert!(p.attempt >= Duration::from_millis(2500), "{p:?}");
        // The second attempt gets what the first and the longest pause leave, which
        // must outlast the store's budget too.
        let second = p.deadline.saturating_sub(p.attempt + p.backoff * 3 / 2);
        assert!(second > Duration::from_secs(2), "{p:?}");
        // N7: a server that can't be connected to is exit 6 within 3 s.
        assert!(p.unreachable <= Duration::from_secs(3), "{p:?}");
        assert!(p.connect < p.unreachable, "{p:?}");
        // Resolving and connecting both end before the attempt does.
        assert!(p.connect * 2 < p.attempt, "{p:?}");
    }

    #[test]
    fn an_imports_attempt_outlasts_the_stores_import_deadline() {
        let p = Policy::default();
        // The store gives an import 60 s (docs/concurrency.md), and the CLI's attempt
        // and request must both end after it, with 12.5 and 15 s to spare for the upload
        // and the decoding.
        assert_eq!(p.attempt + IMPORT_WAIT, Duration::from_millis(72_500));
        assert_eq!(p.deadline + IMPORT_WAIT, Duration::from_secs(75));
    }

    #[test]
    fn an_import_waits_past_the_usual_deadline() {
        let report = r#"{"tasks":1,"links":0,"notes":0,"skipped_links":[]}"#;
        // Later than this policy's attempt and deadline, far inside an import's wait.
        let late = Act::After(Duration::from_secs(1), Box::new(ok(report)));
        let server = TestServer::start(vec![late]);
        let policy = Policy {
            attempt: Duration::from_millis(200),
            deadline: Duration::from_millis(400),
            ..Policy::default()
        };
        let report = client_with(&server, policy)
            .import(ImportFormat::Muster, None, b"{}".to_vec())
            .unwrap();
        assert_eq!(report.tasks, 1);
        assert_eq!(server.seen().len(), 1);
    }

    #[test]
    fn until_the_server_is_reached_resolving_and_connecting_end_within_n7s_3_s() {
        let p = Policy::default();
        for ms in (0..=2980).step_by(10) {
            let elapsed = Duration::from_millis(ms);
            let given = p.limits(false, elapsed);
            assert!(
                elapsed + given.connect * 2 <= Duration::from_secs(3),
                "{elapsed:?}: {given:?}"
            );
            // The whole attempt is bounded by the 5 s deadline, not by the 3 s.
            assert_eq!(
                given.whole,
                p.attempt.min(p.deadline.saturating_sub(elapsed))
            );
            assert!(given.connect * 2 < given.whole, "{elapsed:?}: {given:?}");
        }
        // ureq would read a zero as 1 s.
        let late = Duration::from_secs(4);
        assert_eq!(p.limits(false, late).connect, SHORTEST_CONNECT);
        // Once reached, a connection has its whole time again.
        assert_eq!(p.limits(true, late).connect, p.connect);
    }

    #[test]
    fn a_claim_the_store_answers_after_1_5_s_is_one_attempt_and_succeeds() {
        // The default connect timeout, 1 s, bounds only the connecting, not the answer. That
        // the default attempt outlasts the store's budget is the test above's: here it is
        // long, so that a loaded machine's late answer isn't given up on.
        let policy = Policy {
            attempt: Duration::from_secs(30),
            deadline: Duration::from_secs(60),
            ..Policy::default()
        };
        let server = TestServer::start(vec![
            Act::After(Duration::from_millis(1500), Box::new(ok(r#"{"ok":true}"#))),
            ok("{}"),
        ]);
        let got: serde_json::Value = client_with(&server, policy)
            .write(
                Method::Post,
                "/tasks/uwb-1/claim",
                &serde_json::json!({"lease": "15m"}),
            )
            .unwrap();
        assert_eq!(got["ok"], true);
        assert_eq!(server.seen().len(), 1, "the claim was sent again");
    }

    #[test]
    fn a_claim_that_is_never_answered_is_exit_6_at_the_deadline_with_one_key() {
        let server = TestServer::start(vec![Act::Stall(Duration::from_secs(60)); 8]);
        let policy = Policy::default();
        let start = Instant::now();
        let e = client_with(&server, policy)
            .write::<_, serde_json::Value>(
                Method::Post,
                "/tasks/uwb-1/claim",
                &serde_json::json!({}),
            )
            .unwrap_err();
        let took = start.elapsed();
        assert_eq!(e.exit_code(), ExitCode::Unreachable, "{e}");
        assert!(matches!(e, ClientError::Unreachable { .. }), "{e}");
        // 5 s, written out rather than read from the policy, so another default deadline
        // fails here and not only in the arithmetic of the policy test.
        assert!(e.to_string().contains("within 5s"), "{e}");
        // At the deadline, and not when the server lets go of an attempt, after 60 s.
        assert!(
            took >= Duration::from_millis(4900) && took < Duration::from_secs(50),
            "{took:?}"
        );
        // Two attempts fit, and never a third.
        let seen = server.seen();
        assert_eq!(seen.len(), 2);
        assert_eq!(
            seen[0].headers["idempotency-key"],
            seen[1].headers["idempotency-key"]
        );
    }

    #[test]
    fn a_write_that_times_out_at_2_5_s_is_sent_again_under_its_key_and_answered() {
        let server = TestServer::start(vec![Act::Stall(Duration::from_secs(60)), ok("{}")]);
        let _: serde_json::Value = client_with(&server, Policy::default())
            .write(Method::Post, "/tasks/uwb-1/close", &serde_json::json!({}))
            .unwrap();
        let seen = server.seen();
        assert_eq!(seen.len(), 2);
        assert_eq!(
            seen[0].headers["idempotency-key"],
            seen[1].headers["idempotency-key"]
        );
    }

    #[test]
    fn a_server_never_reached_is_given_up_on_sooner_than_one_that_is_silent() {
        let policy = Policy {
            deadline: Duration::from_secs(120),
            unreachable: Duration::from_millis(500),
            ..fast()
        };
        let port = RefusingPort::hold();
        let start = Instant::now();
        let e = client_at(port.addr(), policy)
            .read::<serde_json::Value>("/status", &[])
            .unwrap_err();
        let took = start.elapsed();
        assert!(is_refusal(&e), "{e:?}");
        assert!(e.to_string().contains("within 500ms"), "{e}");
        // Far short of the deadline, however loaded the machine.
        assert!(
            took >= Duration::from_millis(450) && took < Duration::from_secs(60),
            "{took:?}"
        );
        // One that took the connection and said nothing was reached, so it gets the
        // whole deadline.
        let policy = Policy {
            deadline: Duration::from_millis(1600),
            ..policy
        };
        let server = TestServer::start(vec![Act::Stall(Duration::from_secs(60)); 16]);
        let start = Instant::now();
        let e = client_with(&server, policy)
            .read::<serde_json::Value>("/status", &[])
            .unwrap_err();
        assert!(e.to_string().contains("within 1.6s"), "{e}");
        assert!(start.elapsed() >= Duration::from_millis(1500));
    }

    #[test]
    fn a_server_that_comes_up_late_still_gets_a_whole_attempt_to_answer() {
        // `musterd` restarting: for 1 s no connection is made (refused on Linux, dropped
        // on macOS, by a socket that is bound and doesn't listen yet). Then it is back, and
        // the store takes 5 s over the claim. The answer comes at 6 s or later, past the
        // policy's `unreachable`, which bounds only the connecting. That and the attempt are
        // longer than the defaults, so that a loaded machine connects before the one and is
        // answered before the other; the defaults' own arithmetic has a test above.
        let policy = Policy {
            attempt: Duration::from_secs(60),
            deadline: Duration::from_secs(120),
            unreachable: Duration::from_secs(5),
            ..Policy::default()
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let client = client_at(socket.local_addr().unwrap(), policy);
        std::thread::scope(|s| {
            let claim = s.spawn(|| {
                client.write::<_, serde_json::Value>(
                    Method::Post,
                    "/tasks/uwb-1/claim",
                    &serde_json::json!({}),
                )
            });
            std::thread::sleep(Duration::from_secs(1));
            let listener = socket.listen(16).unwrap().into_std().unwrap();
            listener.set_nonblocking(false).unwrap();
            let slow = Act::After(Duration::from_secs(5), Box::new(ok(r#"{"ok":true}"#)));
            // One for each connection: one given up on before its request was sent takes one.
            let server = TestServer::on(listener, vec![slow; 64]);
            let got = claim.join().unwrap().unwrap();
            assert_eq!(got["ok"], true);
            let seen = server.seen();
            assert_eq!(seen.len(), 1, "the claim was sent again");
            assert!(seen[0].headers.contains_key("idempotency-key"));
        });
    }

    #[test]
    fn an_attempt_that_connects_late_and_runs_into_the_deadline_has_reached_the_server() {
        // No connection is made for 1 s (refused on Linux, dropped on macOS). The attempt
        // that then connects is given only what is left of the deadline, under a whole
        // attempt, and the server says nothing. Its timeout is cut short, but it came
        // after a connection: the server was reached, and the CLI says it gave up at the
        // deadline, not at the limit for a server never reached.
        let policy = Policy {
            attempt: Duration::from_secs(6),
            connect: Duration::from_millis(200),
            deadline: Duration::from_secs(6),
            unreachable: Duration::from_secs(5),
            backoff: Duration::from_millis(20),
            busy_retries: 2,
            busy_pause: Duration::from_millis(20),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let addr = socket.local_addr().unwrap();
        std::thread::scope(|s| {
            let read = s.spawn(|| call(addr, policy));
            std::thread::sleep(Duration::from_secs(1));
            let listener = socket.listen(16).unwrap().into_std().unwrap();
            listener.set_nonblocking(false).unwrap();
            let stall = Act::Stall(Duration::from_secs(60));
            let server = TestServer::on(listener, vec![stall; 64]);
            let e = read.join().unwrap();
            assert!(
                matches!(e, ClientError::Unreachable { deadline, .. } if deadline == policy.deadline),
                "{e:?}"
            );
            assert_eq!(server.seen().len(), 1);
        });
    }

    /// An address where a connection is neither made nor refused, because its SYN is
    /// dropped, for as long as the second value lives. On macOS, a socket that is bound
    /// and doesn't listen does that (Linux refuses it instead).
    #[cfg(target_os = "macos")]
    fn dropping_port() -> (SocketAddr, impl Sized) {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        (socket.local_addr().unwrap(), socket)
    }

    /// An address where a connection is neither made nor refused, because its SYN is
    /// dropped, for as long as the second value lives. On Linux, a listener whose accept
    /// queue is full does that (macOS resets some of those instead).
    #[cfg(not(target_os = "macos"))]
    fn dropping_port() -> (SocketAddr, impl Sized) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        // The shortest queue, which a few connections that nobody accepts fill.
        let listener = socket.listen(1).unwrap().into_std().unwrap();
        let addr = listener.local_addr().unwrap();
        let mut queued = Vec::new();
        loop {
            match TcpStream::connect_timeout(&addr, Duration::from_millis(250)) {
                Ok(stream) => queued.push(stream),
                Err(e) if e.kind() == ErrorKind::TimedOut => return (addr, (listener, queued)),
                Err(e) => panic!("filling the accept queue: {e}"),
            }
            assert!(queued.len() < 64, "the accept queue never filled");
        }
    }

    #[test]
    fn a_connection_that_is_never_made_ends_at_the_connect_timeout_and_not_the_attempts() {
        let (addr, _held) = dropping_port();
        // Only the connect timeout is short. Without it an attempt would wait the whole
        // two minutes, and read as a server that took the request and went silent.
        let policy = Policy {
            attempt: Duration::from_secs(120),
            connect: Duration::from_millis(200),
            deadline: Duration::from_secs(120),
            unreachable: Duration::from_millis(600),
            backoff: Duration::from_millis(20),
            busy_retries: 2,
            busy_pause: Duration::from_millis(20),
        };
        let start = Instant::now();
        let e = call(addr, policy);
        let took = start.elapsed();
        assert!(
            matches!(
                e,
                ClientError::Unreachable {
                    source: ureq::Error::Timeout(ureq::Timeout::Connect),
                    ..
                }
            ),
            "{e:?}"
        );
        assert!(e.to_string().contains("within 600ms"), "{e}");
        assert!(took < Duration::from_secs(60), "{took:?}");
    }

    #[test]
    fn only_an_attempt_that_began_to_write_counts_as_cut_off() {
        // The one that writes comes first: its record mustn't outlast it on this thread.
        for written in [true, false] {
            // Whatever the error says, one a retry may get past...
            let server = TestServer::start(vec![]);
            let mut attempts = 0;
            let mut cut_off = false;
            client(&server)
                .retrying_with(&mut cut_off, |_| {
                    attempts += 1;
                    if attempts > 1 {
                        return Ok(());
                    }
                    if written {
                        wire::record();
                    }
                    Err(ureq::Error::Io(ErrorKind::Other.into()))
                })
                .unwrap();
            assert_eq!(cut_off, written);
            // ...and one that ends the call, as an answer ureq refuses to read does.
            let mut cut_off = false;
            client(&server)
                .retrying_with(&mut cut_off, |_| {
                    if written {
                        wire::record();
                    }
                    Err::<(), _>(ureq::Error::BodyExceedsLimit(1))
                })
                .unwrap_err();
            assert_eq!(cut_off, written);
        }
    }

    #[test]
    fn a_refused_retry_after_a_written_attempt_keeps_the_whole_deadline() {
        let server = TestServer::start(vec![]);
        let policy = Policy {
            unreachable: Duration::from_millis(200),
            ..fast()
        };
        let start = Instant::now();
        let mut attempts = 0;
        let error = client_with(&server, policy)
            .retrying_with(&mut false, |_| {
                attempts += 1;
                if attempts == 1 {
                    wire::record();
                }
                Err::<(), _>(ureq::Error::Io(ErrorKind::ConnectionRefused.into()))
            })
            .unwrap_err();
        let took = start.elapsed();
        assert!(
            matches!(error, ClientError::Unreachable { deadline, .. } if deadline == policy.deadline),
            "{error:?}"
        );
        assert!(took > Duration::from_millis(600), "{took:?}");
    }

    #[test]
    fn a_server_no_connection_is_made_to_is_sent_nothing_and_given_up_on_soon() {
        // A listener that speaks plain HTTP, for a TLS handshake to fail on.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let plain = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let _ = stream.unwrap().write_all(b"HTTP/1.1 400 X\r\n\r\n");
            }
        });
        let port = RefusingPort::hold();
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut servers = vec![
            format!("http://{}", port.addr()),
            "http://no-such-host.invalid:7070".to_owned(),
            // A documentation address: no route to it, or nothing that answers.
            "http://[2001:db8::1]:7070".to_owned(),
            format!("https://{plain}"),
        ];
        // A socket this user may not open (unless the user is root).
        #[cfg(unix)]
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let path = dir.path().join("muster.sock");
            let socket = std::os::unix::net::UnixListener::bind(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
            if std::os::unix::net::UnixStream::connect(&path).is_err() {
                servers.push(path.to_str().unwrap().to_owned());
            }
            drop(socket);
        }
        for server in servers {
            // An import's deadline is over 70 s: only `unreachable` ends this soon.
            let client = Client::with_policy(
                server.parse().unwrap(),
                MachineToken::from_text_for_test(TOKEN),
                "mac:human".parse().unwrap(),
                None,
                fast(),
            );
            let start = Instant::now();
            let failed = client
                .import(ImportFormat::Muster, None, b"{}\n".to_vec())
                .unwrap_err();
            let took = start.elapsed();
            let error = failed.error;
            assert!(!failed.cut_off, "{server}: {error:?}");
            assert!(failed.status.is_none(), "{server}");
            assert_eq!(
                error.exit_code(),
                ExitCode::Unreachable,
                "{server}: {error:?}"
            );
            assert!(took < Duration::from_secs(60), "{server}: {took:?}");
        }
    }

    /// A listener on exactly `addr`: another test's, had it been given that port.
    #[cfg(not(target_os = "macos"))]
    fn listen_on(addr: SocketAddr) -> std::io::Result<TcpListener> {
        TcpListener::bind(addr)
    }

    /// A listener on exactly `addr`: another test's, had it been given that port. Without
    /// `SO_REUSEADDR`: on macOS a socket that sets it and names the port can listen beside
    /// the connection that holds it. No test here names a port; each asks for port 0,
    /// which never gives out a held one.
    #[cfg(target_os = "macos")]
    fn listen_on(addr: SocketAddr) -> std::io::Result<TcpListener> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()?;
        let _entered = runtime.enter();
        let socket = tokio::net::TcpSocket::new_v4()?;
        socket.bind(addr)?;
        let listener = socket.listen(16)?.into_std()?;
        listener.set_nonblocking(false)?;
        Ok(listener)
    }

    /// A client of whatever is at `addr`, with the tests' policy.
    fn client_at(addr: SocketAddr, policy: Policy) -> Client {
        Client::with_policy(
            format!("http://{addr}").parse().unwrap(),
            MachineToken::from_text_for_test(TOKEN),
            "mac:human".parse().unwrap(),
            None,
            policy,
        )
    }

    /// Whether `e` is exit 6 with a refused connection as its cause.
    fn is_refusal(e: &ClientError) -> bool {
        matches!(
            e,
            ClientError::Unreachable {
                source: ureq::Error::Io(io),
                ..
            } if io.kind() == ErrorKind::ConnectionRefused
        )
    }

    /// A listener comes for `addr`, and would answer 401 as a `musterd` does to a token it
    /// doesn't know: another test's, had it been given the port.
    fn a_listener_comes_for(addr: SocketAddr) -> std::io::Result<()> {
        let problem = Problem::new(ExitCode::Unauthorized, "unknown token").unwrap();
        let unauthorized = Act::Answer {
            status: problem.status(),
            headers: vec![("Content-Type", "application/problem+json".into())],
            body: serde_json::to_string(&problem).unwrap(),
        };
        listen_on(addr).map(|listener| drop(TestServer::on(listener, vec![unauthorized])))
    }

    /// How a call of whatever is at `addr` ended, under `policy`.
    fn call(addr: SocketAddr, policy: Policy) -> ClientError {
        client_at(addr, policy)
            .read::<serde_json::Value>("/status", &[])
            .unwrap_err()
    }

    #[test]
    fn a_listener_that_comes_at_once_gets_a_freed_port_and_never_a_held_one() {
        // The control, so the test can see the race: a port bound and freed. The listener
        // gets it, and the call ends in its answer, not in exit 6. Another test may get
        // in between the two, so a few ports are tried; one another test took is never
        // called, since what answers there is that test's server.
        let freed = (0..8)
            .map(|_| {
                TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                    .unwrap()
                    .local_addr()
                    .unwrap()
            })
            .find(|&freed| a_listener_comes_for(freed).is_ok())
            .expect("a freed port can be bound again");
        // A listener answers, so no timer may run out before it does (see [`patient`]).
        let e = call(freed, patient());
        assert_eq!(e.exit_code(), ExitCode::Unauthorized, "{e}");
        // A held port: the listener is turned away, and the connection is still refused.
        let held = RefusingPort::hold();
        let came = a_listener_comes_for(held.addr());
        assert_eq!(came.map_err(|e| e.kind()), Err(ErrorKind::AddrInUse));
        let e = call(held.addr(), fast());
        assert_eq!(e.exit_code(), ExitCode::Unreachable, "{e}");
        assert!(is_refusal(&e), "{e:?}");
    }

    #[test]
    fn a_refused_connection_is_retried_until_the_deadline_then_exit_6() {
        let port = RefusingPort::hold();
        let c = client_at(port.addr(), fast());
        let start = Instant::now();
        let e = c.read::<serde_json::Value>("/status", &[]).unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::Unreachable, "{e}");
        assert!(is_refusal(&e), "{e:?}");
        let took = start.elapsed();
        assert!(e.to_string().contains("within 900ms"), "{e}");
        assert!(took >= Duration::from_millis(800), "{took:?}");
        // The secret stays out of every message.
        assert!(!format!("{e} {e:?}").contains(TOKEN));
    }

    fn timeout() -> ureq::Error {
        ureq::Error::Timeout(ureq::Timeout::Global)
    }

    #[test]
    fn a_timeout_cut_short_by_the_deadline_is_not_a_cause() {
        let policy = Policy {
            attempt: Duration::from_secs(1),
            connect: Duration::from_millis(400),
            ..fast()
        };
        let cut = |e: &ureq::Error, whole_ms: u64, connect_ms: u64| {
            let given = Limits {
                whole: Duration::from_millis(whole_ms),
                connect: Duration::from_millis(connect_ms),
            };
            cut_short(e, given, &policy)
        };
        // Given less than an attempt's time: its timeout is the deadline's own.
        assert!(cut(&timeout(), 3, 400));
        assert!(cut(&timeout(), 999, 400));
        // A full attempt's timeout is the server's silence.
        assert!(!cut(&timeout(), 1000, 10));
        // Resolving and connecting are judged by their own time.
        for phase in [ureq::Timeout::Resolve, ureq::Timeout::Connect] {
            assert!(cut(&ureq::Error::Timeout(phase), 1000, 399));
            assert!(!cut(&ureq::Error::Timeout(phase), 3, 400));
        }
        // Another failure is a cause however little time was left.
        assert!(!cut(&ureq::Error::ConnectionFailed, 3, 10));
        assert!(!cut(&ureq::Error::HostNotFound, 3, 10));
    }

    #[test]
    fn exit_6_reports_the_last_failure_that_wasnt_the_deadlines_own_timeout() {
        let text = |e: ureq::Error| e.to_string();
        let refused = || ureq::Error::ConnectionFailed;
        // A last attempt cut short gives way to the cause before it...
        assert_eq!(
            text(reported(Some(refused()), timeout(), true)),
            text(refused())
        );
        // ...and is the answer only when nothing else failed.
        assert_eq!(text(reported(None, timeout(), true)), text(timeout()));
        // A last failure that is a cause is reported, whatever came before.
        assert_eq!(
            text(reported(Some(timeout()), refused(), false)),
            text(refused())
        );
        assert_eq!(
            text(reported(Some(refused()), ureq::Error::HostNotFound, false)),
            text(ureq::Error::HostNotFound)
        );
        assert_ne!(text(refused()), text(timeout()));
    }

    #[test]
    fn a_refused_connection_ends_in_connection_refused_whatever_the_last_attempt_had_left() {
        let port = RefusingPort::hold();
        // An attempt may take longer than the deadline leaves, so every attempt is cut
        // short, the last one to the few milliseconds left; every run still ends in the
        // refusal. The deadline is long enough for a loaded machine to see one: given
        // 60 ms, a starved first attempt ran out of time before it was refused, and the
        // deadline's own timeout is then the right answer. The runs go side by side, so the
        // test takes one deadline and not thirty.
        let policy = Policy {
            attempt: Duration::from_secs(2),
            connect: Duration::from_secs(2),
            deadline: Duration::from_secs(1),
            unreachable: Duration::from_secs(1),
            backoff: Duration::from_millis(4),
            busy_retries: 2,
            busy_pause: Duration::from_millis(20),
        };
        let ends: Vec<ClientError> = std::thread::scope(|s| {
            let runs: Vec<_> = (0..30)
                .map(|_| {
                    s.spawn(|| {
                        client_at(port.addr(), policy)
                            .read::<serde_json::Value>("/status", &[])
                            .unwrap_err()
                    })
                })
                .collect();
            runs.into_iter().map(|run| run.join().unwrap()).collect()
        });
        for (run, e) in ends.iter().enumerate() {
            // The refusal, and so never the deadline's own timeout.
            assert!(is_refusal(e), "run {run}: {e:?}");
            assert!(e.to_string().contains("no answer from"), "{e}");
        }
    }

    #[test]
    fn a_problem_is_final_and_ends_in_its_exit_code() {
        let problem = serde_json::to_string(
            &Problem::new(ExitCode::AlreadyClaimed, "already claimed by mac:w-build-3")
                .unwrap()
                .with_task("uwb-17".parse().unwrap()),
        )
        .unwrap();
        let server = TestServer::start(vec![
            Act::Answer {
                status: 409,
                headers: vec![("Content-Type", "application/problem+json".into())],
                body: problem,
            },
            ok("{}"),
        ]);
        let e = client(&server)
            .write::<_, serde_json::Value>(
                Method::Post,
                "/tasks/uwb-17/claim",
                &serde_json::json!({}),
            )
            .unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::AlreadyClaimed);
        // One request: the problem wasn't retried.
        assert_eq!(server.seen().len(), 1);
        match e {
            ClientError::Server(p) => {
                assert_eq!(p.task().map(ToString::to_string).as_deref(), Some("uwb-17"));
                assert_eq!(p.detail(), "already claimed by mac:w-build-3");
            }
            other => panic!("{other:?}"),
        }
    }

    /// The answer to a request that waited too long for a turn.
    fn answered_busy() -> Act {
        Act::Answer {
            status: 503,
            headers: vec![
                ("Content-Type", "application/problem+json".into()),
                ("Retry-After", "1".into()),
            ],
            body: serde_json::to_string(&Problem::new(ExitCode::Busy, "busy").unwrap()).unwrap(),
        }
    }

    #[test]
    fn a_busy_read_is_sent_again_twice_at_most() {
        let server = TestServer::start(vec![answered_busy(), answered_busy(), ok("{}")]);
        let _: serde_json::Value = client(&server).read("/tasks", &[]).unwrap();
        assert_eq!(server.seen().len(), 3);

        let server = TestServer::start(vec![
            answered_busy(),
            answered_busy(),
            answered_busy(),
            ok("{}"),
        ]);
        let e = client(&server)
            .read::<serde_json::Value>("/tasks", &[])
            .unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::Busy, "{e}");
        assert_eq!(server.seen().len(), 3);

        let server = TestServer::start(vec![answered_busy(), ok("{}")]);
        let c = client(&server).with_busy_retries(0);
        let e = c.read::<serde_json::Value>("/tasks", &[]).unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::Busy, "{e}");
        assert_eq!(server.seen().len(), 1);
    }

    /// The attempt that was refused wrote nothing, but an earlier one with no answer may have.
    #[test]
    fn a_busy_write_after_an_unanswered_attempt_says_it_may_have_committed() {
        for (script, says) in [
            (vec![answered_busy()], false),
            (vec![Act::Hang, answered_busy()], true),
        ] {
            let server = TestServer::start(script);
            let e = client(&server)
                .write::<_, serde_json::Value>(Method::Post, "/tasks", &serde_json::json!({}))
                .unwrap_err();
            let ClientError::Server(problem) = e else {
                panic!("{e:?}");
            };
            assert_eq!(problem.code(), ExitCode::Busy);
            let detail = problem.detail();
            assert!(detail.starts_with("busy"), "{detail}");
            assert_eq!(detail.contains("may have committed"), says, "{detail}");
        }
    }

    /// Only a busy write is told so, and the problem still names its task.
    #[test]
    fn only_a_busy_write_is_told_of_its_unanswered_attempt() {
        let refused = |code| {
            let task = "uwb-17".parse().unwrap();
            let problem = Problem::new(code, "no").unwrap().with_task(task);
            Act::Answer {
                status: problem.status(),
                headers: vec![("Content-Type", "application/problem+json".into())],
                body: serde_json::to_string(&problem).unwrap(),
            }
        };
        for (code, read, says) in [
            (ExitCode::Busy, false, true),
            (ExitCode::Busy, true, false),
            (ExitCode::BadInput, false, false),
        ] {
            let server = TestServer::start(vec![Act::Hang, refused(code)]);
            let c = client(&server).with_busy_retries(0);
            let answer = if read {
                c.read::<serde_json::Value>("/tasks", &[])
            } else {
                c.write(Method::Post, "/tasks", &serde_json::json!({}))
            };
            let ClientError::Server(problem) = answer.unwrap_err() else {
                panic!("{code:?} wasn't the server's answer");
            };
            assert_eq!(problem.code(), code);
            assert_eq!(problem.detail() != "no", says, "{}", problem.detail());
            let task = problem.task().map(ToString::to_string);
            assert_eq!(task.as_deref(), Some("uwb-17"));
        }
    }

    #[test]
    fn a_busy_write_is_the_callers_to_repeat_not_retried_here() {
        // docs/concurrency.md: `musterd` has already retried its conflict, and exit 5
        // tells the agent to try again after a second.
        let server = TestServer::start(vec![answered_busy(), ok("{}")]);
        // Waiting out a busy answer, as a read does, would take two minutes at least.
        let policy = Policy {
            busy_pause: Duration::from_secs(120),
            ..patient()
        };
        let start = Instant::now();
        let e = client_with(&server, policy)
            .write::<_, serde_json::Value>(
                Method::Post,
                "/tasks/uwb-1/close",
                &serde_json::json!({}),
            )
            .unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::Busy, "{e}");
        assert!(matches!(e, ClientError::Server(_)), "{e}");
        assert_eq!(server.seen().len(), 1);
        assert!(start.elapsed() < Duration::from_secs(60));
    }

    /// The version headers `musterd` sends on every response.
    fn current() -> Versions {
        Versions {
            api: Some(API_VERSION.to_string()),
            min_cli: Some(CLI_VERSION.to_owned()),
        }
    }

    fn reply(status: u16, body: &str) -> Reply {
        Reply {
            status,
            versions: current(),
            zstd: false,
            body: body.as_bytes().to_vec(),
        }
    }

    #[test]
    fn every_problem_ends_in_its_own_exit_code() {
        for code in ExitCode::ALL.into_iter().skip(1) {
            let p = Problem::new(code, "x").unwrap();
            let r = reply(p.status(), &serde_json::to_string(&p).unwrap());
            let e = interpret::<serde_json::Value>(&r).unwrap_err();
            assert_eq!(e.exit_code(), code);
            assert!(matches!(e, ClientError::Server(_)));
        }
    }

    #[test]
    fn any_problem_survives_the_wire_to_the_same_exit_code_and_text() {
        use proptest::prelude::*;
        use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
        let codes = prop::sample::select(ExitCode::ALL[1..].to_vec());
        let strategy = (codes, ".{0,60}", prop::option::of(1_u32..9999));
        let mut runner = TestRunner::new_with_rng(
            Config {
                cases: 256,
                ..Config::default()
            },
            TestRng::from_seed(RngAlgorithm::ChaCha, &[7; 32]),
        );
        runner
            .run(&strategy, |(code, detail, task)| {
                let mut p = Problem::new(code, detail.clone()).unwrap();
                if let Some(n) = task {
                    p = p.with_task(format!("uwb-{n}").parse().unwrap());
                }
                let r = reply(p.status(), &serde_json::to_string(&p).unwrap());
                match interpret::<serde_json::Value>(&r) {
                    Err(ClientError::Server(got)) => {
                        prop_assert_eq!(got.code(), code);
                        prop_assert_eq!(got.detail(), detail.as_str());
                        prop_assert_eq!(got, p);
                    }
                    other => prop_assert!(false, "{other:?}"),
                }
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn an_error_status_without_a_problem_still_gets_the_right_exit_code() {
        let code = |status, body: &str| {
            interpret::<serde_json::Value>(&reply(status, body))
                .unwrap_err()
                .exit_code()
        };
        assert_eq!(code(401, ""), ExitCode::Unauthorized);
        assert_eq!(code(403, "forbidden"), ExitCode::Unauthorized);
        assert_eq!(code(426, ""), ExitCode::VersionMismatch);
        assert_eq!(code(502, "<html>bad gateway</html>"), ExitCode::Unreachable);
        assert_eq!(code(503, ""), ExitCode::Unreachable);
        assert_eq!(code(504, ""), ExitCode::Unreachable);
        assert_eq!(code(500, ""), ExitCode::Internal);
        assert_eq!(code(404, "not json"), ExitCode::Internal);
        assert_eq!(code(302, ""), ExitCode::Internal);
        // A problem whose type, title or status disagrees with its code is no problem.
        let mut j = serde_json::to_value(Problem::new(ExitCode::NotFound, "x").unwrap()).unwrap();
        j["status"] = 200.into();
        assert_eq!(code(404, &j.to_string()), ExitCode::Internal);
    }

    #[test]
    fn a_success_that_isnt_what_the_operation_returns_is_internal() {
        #[derive(Debug, serde::Deserialize)]
        struct Wants {
            _n: u32,
        }
        let e = interpret::<Wants>(&reply(200, r#"{"n": "x"}"#)).unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::Internal);
        assert!(matches!(
            e,
            ClientError::Response(ResponseError::Unreadable(_))
        ));
        assert!(interpret::<()>(&reply(204, "")).is_ok());
        let e = interpret::<Wants>(&reply(204, "")).unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::Internal);
    }

    fn with_versions(api: Option<&str>, min: Option<&str>) -> Result<(), ClientError> {
        let r = Reply {
            status: 200,
            zstd: false,
            versions: Versions {
                api: api.map(str::to_owned),
                min_cli: min.map(str::to_owned),
            },
            body: b"{}".to_vec(),
        };
        interpret::<serde_json::Value>(&r).map(|_| ())
    }

    #[test]
    fn a_newer_api_or_a_server_that_dropped_this_cli_is_exit_7() {
        assert!(with_versions(Some("1"), Some("0.1.0")).is_ok());
        assert!(with_versions(Some("1"), Some(CLI_VERSION)).is_ok());
        for (api, min) in [
            // A response without either header isn't one `musterd` sent.
            (None, None),
            (Some("1"), None),
            (None, Some(CLI_VERSION)),
            (Some("2"), None),
            (Some("1"), Some("99.0.0")),
            (Some("1"), Some("0.99.0")),
            (Some("one"), None),
            (Some("1"), Some("1.0")),
            (None, Some("")),
        ] {
            let e = with_versions(api, min).unwrap_err();
            assert_eq!(e.exit_code(), ExitCode::VersionMismatch, "{api:?} {min:?}");
            assert!(matches!(e, ClientError::Version(_)), "{api:?} {min:?}");
        }
        // Checked before the body is read, so a problem in a newer format is still exit 7.
        let r = Reply {
            status: 500,
            zstd: false,
            versions: Versions {
                api: Some("9".into()),
                min_cli: Some(CLI_VERSION.to_owned()),
            },
            body: b"\x00 not even json".to_vec(),
        };
        assert_eq!(
            interpret::<()>(&r).unwrap_err().exit_code(),
            ExitCode::VersionMismatch
        );
    }

    #[test]
    fn an_answer_without_version_headers_is_exit_7_and_final() {
        let server = TestServer::start(vec![Act::Unversioned(r#"{"a":1}"#), ok("{}")]);
        let e = client(&server)
            .read::<serde_json::Value>("/ready", &[])
            .unwrap_err();
        assert!(
            matches!(
                e,
                ClientError::Version(VersionError::Missing {
                    header: HEADER_API_VERSION
                })
            ),
            "{e}"
        );
        assert_eq!(e.exit_code(), ExitCode::VersionMismatch);
        assert_eq!(server.seen().len(), 1);
    }

    #[test]
    fn keys_are_128_random_bits_as_32_lowercase_hex_digits() {
        use proptest::prelude::*;
        use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
        let seen = RefCell::new(std::collections::HashSet::new());
        let mut runner = TestRunner::new_with_rng(
            Config {
                cases: 512,
                ..Config::default()
            },
            TestRng::from_seed(RngAlgorithm::ChaCha, &[3; 32]),
        );
        // The strategy is only a case counter: the keys come from the system's randomness.
        runner
            .run(&any::<u8>(), |_| {
                let key = new_key().unwrap();
                let s = key.as_str();
                prop_assert_eq!(s.len(), 32);
                prop_assert!(s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
                prop_assert!(seen.borrow_mut().insert(s.to_owned()), "repeated key {}", s);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn query_values_are_escaped_so_that_they_decode_to_what_was_given() {
        use proptest::prelude::*;
        use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
        fn unescape(s: &str) -> String {
            let b = s.as_bytes();
            let mut out = Vec::new();
            let mut i = 0;
            while i < b.len() {
                if b[i] == b'%' {
                    out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
                    i += 3;
                } else {
                    out.push(b[i]);
                    i += 1;
                }
            }
            String::from_utf8(out).unwrap()
        }
        let mut runner = TestRunner::new_with_rng(
            Config {
                cases: 256,
                ..Config::default()
            },
            TestRng::from_seed(RngAlgorithm::ChaCha, &[5; 32]),
        );
        runner
            .run(&(".{0,40}", ".{0,40}"), |(k, v)| {
                let q = query_string(&[(&k, &v)]);
                let (key, value) = q.strip_prefix('?').unwrap().split_once('=').unwrap();
                // Nothing that would end a pair or a URL is left in the text.
                prop_assert!(!value.contains(['&', '=', '#', ' ', '?']));
                prop_assert_eq!(unescape(key), k);
                prop_assert_eq!(unescape(value), v);
                Ok(())
            })
            .unwrap();
        assert_eq!(query_string(&[]), "");
        assert_eq!(query_string(&[("a", "1"), ("b", "2")]), "?a=1&b=2");
    }

    #[test]
    fn a_redirect_is_an_unexpected_answer_not_followed() {
        let server = TestServer::start(vec![
            Act::Answer {
                status: 307,
                headers: vec![("Location", "http://127.0.0.1:1/".into())],
                body: String::new(),
            },
            ok("{}"),
        ]);
        let e = client(&server)
            .read::<serde_json::Value>("/status", &[])
            .unwrap_err();
        assert!(matches!(e, ClientError::Status(307)), "{e}");
        assert_eq!(server.seen().len(), 1);
    }
}
