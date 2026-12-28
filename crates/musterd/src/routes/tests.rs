//! The `/v1` routes against T0's `MemStore`, through `tower::ServiceExt::oneshot` and D1's
//! authentication fakes: each operation's success and its documented errors, idempotent
//! replay, validation at the boundary, who an event names, and that the router's routes are
//! `OPERATIONS`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode, header};
use http_body_util::BodyExt;
use jiff::{SignedDuration, Timestamp};
use muster_api::{Method, Problem};
use muster_core::{AgentId, ExitCode, TaskId};
use muster_testkit::mem::{MemClock, MemStore};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::auth::{Auth, FixedPeers, MachineTokens, TokenHash, UserId};
use crate::config::Config;
use crate::{AppState, router};

mod alloperations;
mod compression;
mod errors;
mod idempotency;
mod import;
mod import_files;
mod import_memory;
mod indexed;
mod reads;
mod validation;
mod versions;
mod write_memory;
mod writes;

const OWNER: UserId = UserId(1001);
/// The PC, which the server runs on.
const PC: Ipv4Addr = Ipv4Addr::new(100, 99, 23, 103);
const MAC: Ipv4Addr = Ipv4Addr::new(100, 120, 115, 53);

fn config() -> Config {
    config_with("")
}

/// The tests' config, with `extra` lines at its top level.
fn config_with(extra: &str) -> Config {
    Config::parse(
        &(extra.to_owned()
            + r#"
bind = "100.99.23.103:7070"
allowed_peers = ["alans-macbook-pro", "acruzdebian"]
machine_tokens = "/home/acruzgon/.local/state/musterd/machine-tokens.toml"
database_url = "ws://127.0.0.1:8000"
database_user = "musterd"

[push.webhook.ops]
url = "https://hooks.example.net/muster"
secret = "replace-with-a-long-random-string"
"#),
        std::path::Path::new("musterd.toml"),
        None,
    )
    .unwrap()
}

fn t0() -> Timestamp {
    "2026-11-24T00:00:00Z".parse().unwrap()
}

/// The machines `mac` and `debian`, each at its peer's address and with its token.
fn auth(config: &Config) -> Arc<Auth<FixedPeers>> {
    Arc::new(Auth::for_config(
        FixedPeers::new()
            .with(IpAddr::V4(PC), "acruzdebian", Some(OWNER))
            .with(IpAddr::V4(MAC), "alans-macbook-pro", Some(OWNER)),
        config,
        Arc::new(MachineTokens::new([
            ("mac".parse().unwrap(), TokenHash::of("mac-token")),
            ("debian".parse().unwrap(), TokenHash::of("debian-token")),
        ])),
    ))
}

/// A server over a [`MemStore`] and a clock the test moves.
struct App {
    routes: Router,
    store: Arc<MemStore>,
    clock: MemClock,
    state: AppState<MemStore>,
    keys: AtomicU64,
}

impl App {
    fn new() -> Self {
        Self::with_config(config())
    }

    fn with_config(config: Config) -> Self {
        let clock = MemClock::new(t0());
        let store = Arc::new(MemStore::new(clock.clone()));
        let auth = auth(&config);
        let shared = clock.clone();
        let state =
            AppState::new(Arc::clone(&store), config).with_clock(Arc::new(move || shared.now()));
        Self {
            routes: router(state.clone(), auth),
            store,
            clock,
            state,
            keys: AtomicU64::new(0),
        }
    }

    /// Moves the clock on, as time passes between requests.
    fn advance(&self, by: SignedDuration) {
        self.clock.advance(by).unwrap();
    }

    /// Sends a request, after moving the clock on by 10 ms: on a stopped `MemClock` the
    /// clock guard would report the clock behind right after a write (#29's audit).
    async fn send(&self, mut req: Req) -> Reply {
        let body = req.body.take().map_or_else(Body::empty, Body::from);
        self.send_body(req, body).await
    }

    /// [`Self::send`], with `body` in place of the request's own.
    async fn send_body(&self, req: Req, body: Body) -> Reply {
        self.advance(SignedDuration::from_millis(10));
        let mut builder = Request::builder()
            .method(req.method)
            .uri(format!("/v1{}", req.path));
        if let Some(token) = req.token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        if let Some(agent) = &req.agent {
            builder = builder.header("muster-agent", agent);
        }
        for key in &req.keys {
            builder = builder.header("idempotency-key", key);
        }
        for (name, value) in &req.headers {
            builder = builder.header(*name, value);
        }
        let mut request = builder.body(body).unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::new(IpAddr::V4(MAC), 40000)));
        let response = self.routes.clone().oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        Reply {
            status: parts.status,
            headers: parts.headers,
            bytes: body.collect().await.unwrap().to_bytes().to_vec(),
        }
    }

    /// A key no earlier call used, quoted as the header wants.
    fn fresh_key(&self) -> String {
        format!("\"k{}\"", self.keys.fetch_add(1, Ordering::SeqCst))
    }

    async fn get(&self, path: &str) -> Reply {
        self.send(Req::get(path)).await
    }

    /// A write as `mac:w1` with a fresh key.
    async fn post(&self, path: &str, body: &Value) -> Reply {
        self.send(Req::write(Method::Post, path, body).key(&self.fresh_key()))
            .await
    }

    async fn patch(&self, path: &str, body: &Value) -> Reply {
        self.send(Req::write(Method::Patch, path, body).key(&self.fresh_key()))
            .await
    }

    async fn delete(&self, path: &str) -> Reply {
        self.send(Req::delete(path).key(&self.fresh_key())).await
    }

    /// The `uwb` project, which tasks are made in.
    async fn project(&self) {
        let reply = self
            .post(
                "/projects",
                &json!({"key": "uwb", "name": "UWB positioning"}),
            )
            .await;
        reply.expect(StatusCode::CREATED);
    }

    /// A new task in `uwb`; its id.
    async fn task(&self, title: &str) -> TaskId {
        let reply = self
            .post("/tasks", &json!({"project": "uwb", "title": title}))
            .await;
        reply.expect(StatusCode::CREATED);
        reply.json()["id"].as_str().unwrap().parse().unwrap()
    }

    /// `agent` claims `id`; the token.
    async fn claim(&self, agent: &str, id: &TaskId) -> String {
        let reply = self
            .send(
                Req::write(Method::Post, &format!("/tasks/{id}/claim"), &json!({}))
                    .agent(agent)
                    .key(&self.fresh_key()),
            )
            .await;
        reply.expect(StatusCode::OK);
        reply.json()["token"].as_str().unwrap().to_owned()
    }
}

/// A request in the making: a machine's token and an agent of it by default.
#[derive(Debug, Clone)]
struct Req {
    method: axum::http::Method,
    path: String,
    token: Option<&'static str>,
    agent: Option<String>,
    keys: Vec<String>,
    headers: Vec<(&'static str, String)>,
    body: Option<Vec<u8>>,
}

impl Req {
    fn new(method: Method, path: &str) -> Self {
        Self {
            method: match method {
                Method::Get => axum::http::Method::GET,
                Method::Post => axum::http::Method::POST,
                Method::Patch => axum::http::Method::PATCH,
                Method::Delete => axum::http::Method::DELETE,
            },
            path: path.to_owned(),
            token: Some("mac-token"),
            agent: Some("mac:w1".to_owned()),
            keys: Vec::new(),
            headers: Vec::new(),
            body: None,
        }
    }

    fn get(path: &str) -> Self {
        Self::new(Method::Get, path)
    }

    fn delete(path: &str) -> Self {
        Self::new(Method::Delete, path)
    }

    fn write(method: Method, path: &str, body: &Value) -> Self {
        Self::new(method, path).json(body)
    }

    fn json(mut self, body: &Value) -> Self {
        self.body = Some(body.to_string().into_bytes());
        self
    }

    fn raw(mut self, body: &str) -> Self {
        self.body = Some(body.to_owned().into_bytes());
        self
    }

    fn bytes(mut self, body: Vec<u8>) -> Self {
        self.body = Some(body);
        self
    }

    fn agent(mut self, agent: &str) -> Self {
        self.agent = Some(agent.to_owned());
        self
    }

    fn key(mut self, key: &str) -> Self {
        self.keys.push(key.to_owned());
        self
    }

    fn header(mut self, name: &'static str, value: &str) -> Self {
        self.headers.push((name, value.to_owned()));
        self
    }

    fn debian(mut self, agent: &str) -> Self {
        self.token = Some("debian-token");
        self.agent = Some(agent.to_owned());
        self
    }
}

/// What came back.
#[derive(Debug)]
struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    bytes: Vec<u8>,
}

impl Reply {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes)
            .unwrap_or_else(|e| panic!("not JSON ({e}): {}", self.text()))
    }

    /// Asserts the status, showing the body when it differs.
    #[track_caller]
    fn expect(&self, status: StatusCode) -> &Self {
        assert_eq!(self.status, status, "{}", self.text());
        self
    }

    /// The `detail` of the answer, if it is a problem.
    fn problem_detail(&self) -> Option<String> {
        serde_json::from_slice::<Problem>(&self.bytes)
            .ok()
            .map(|p| p.detail().to_owned())
    }

    /// The answer as a problem, whose status and `Content-Type` it has checked.
    #[track_caller]
    fn problem(&self) -> Problem {
        assert_eq!(
            self.headers[header::CONTENT_TYPE],
            "application/problem+json",
            "{}",
            self.text()
        );
        let problem: Problem = serde_json::from_slice(&self.bytes)
            .unwrap_or_else(|e| panic!("not a problem ({e}): {}", self.text()));
        assert_eq!(self.status.as_u16(), problem.status(), "{}", self.text());
        problem
    }

    /// Asserts a problem with this exit code.
    #[track_caller]
    fn expect_problem(&self, code: ExitCode) -> Problem {
        let problem = self.problem();
        assert_eq!(problem.code(), code, "{}", problem.detail());
        problem
    }
}

fn agent(text: &str) -> AgentId {
    text.parse().unwrap()
}

fn id(text: &str) -> TaskId {
    text.parse().unwrap()
}
