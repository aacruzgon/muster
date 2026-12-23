//! A body or note over 1 MiB, up to the request limit of 4 MiB, through `musterd`'s routes on
//! the real store, against a throwaway SurrealDB 4.0.1 from `muster_testkit`'s `ScratchServer`
//! migrated by `muster_admin` (GitHub #429). Until migration 0010 the `words` analyzer's
//! function refused text over 1 MiB, so such a write was answered 503 (exit 6). Skipped without
//! a `surreal` binary unless `MUSTER_REQUIRE_SURREAL=1`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt as _;
use muster_store::{ConnectOptions, Connection, Credentials, Password, migrate};
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};
use musterd::auth::{Auth, FixedPeers, MachineTokens, TokenHash, UserId};
use musterd::config::Config;
use musterd::{AppState, Backoff, router, start_store};
use serde_json::{Value, json};
use tower::ServiceExt as _;

const MIB: usize = 1 << 20;

fn as_user(endpoint: &str, login: &Login) -> ConnectOptions {
    ConnectOptions::new(
        format!("ws://{endpoint}"),
        NAMESPACE,
        DATABASE,
        Credentials::Database {
            username: login.username.clone(),
            password: Password::new(login.password.clone()),
        },
    )
}

/// `musterd`'s routes on a scratch server migrated by `muster_admin`; `None` to skip.
async fn app() -> Option<(ScratchServer, Router)> {
    let server = ScratchServer::start_or_skip(Storage::Memory).await?;
    let admin = Connection::open(&as_user(&server.address(), server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    let backoff = Backoff {
        first: Duration::from_millis(50),
        max: Duration::from_millis(200),
    };
    // Storing and encoding several MiB in a debug build can outlast the store's 2 s deadline on
    // a loaded machine, whatever is indexed; this test checks that >1 MiB text is written and
    // found, not the deadline, which `muster-store`'s dense-body test covers.
    let options = ConnectOptions {
        transaction_timeout: Duration::from_secs(30),
        ..as_user(&server.address(), server.musterd().unwrap())
    };
    let store = start_store(options, backoff).await.unwrap();
    let state = tempfile::tempdir().unwrap();
    let text = format!(
        "bind = \"127.0.0.1:7070\"\nallowed_peers = [\"acruzdebian\"]\n\
         machine_tokens = \"{}\"\ndatabase_url = \"ws://{}\"\ndatabase_user = \"musterd\"\n\
         notifier_cursor = \"{}\"\n",
        state.path().join("machine-tokens.toml").display(),
        server.address(),
        state.path().join("notifier-cursor").display(),
    );
    let config = Config::parse(&text, Path::new("musterd.toml"), None).unwrap();
    let peers = FixedPeers::new().with(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        "acruzdebian",
        Some(UserId(1001)),
    );
    let tokens = MachineTokens::new([("debian".parse().unwrap(), TokenHash::of("debian-token"))]);
    let auth = Arc::new(Auth::for_config(peers, &config, Arc::new(tokens)));
    Some((server, router(AppState::new(Arc::new(store), config), auth)))
}

/// Sends `body` (JSON, or none) to `uri` as `debian:orch`: its status and JSON answer.
async fn send(app: &Router, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    static KEYS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let key = KEYS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, "Bearer debian-token")
        .header("muster-agent", "debian:orch")
        .header("idempotency-key", format!("\"long-{key}\""));
    let body = match body {
        Some(json) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            let bytes = serde_json::to_vec(&json).unwrap();
            assert!(bytes.len() <= 4 * MIB, "{} bytes", bytes.len());
            Body::from(bytes)
        }
        None => Body::empty(),
    };
    let mut request = request.body(body).unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, 40000))));
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// About `bytes` bytes of plain text with stopwords and punctuation, `word` at its start, and
/// `quokka` at its end, far past what search indexes.
fn long_text(bytes: usize, word: &str) -> String {
    const LINE: &str = "The relay fails in the reaper, and the outage is over. ";
    let rest = LINE.repeat(bytes / LINE.len());
    format!("{word} {rest}quokka.")
}

/// Created with a body of 1.5 MiB and of nearly 4 MiB, edited to one of 1.5 MiB, and noted
/// with 1.5 MiB and nearly 4 MiB: each write is 201 or 200, and a search finds each text by the
/// words search indexes, not by the word at its end.
#[tokio::test(flavor = "multi_thread")]
async fn bodies_and_notes_over_1_mib_are_written_and_found() {
    let Some((_server, app)) = app().await else {
        return;
    };
    let project = json!({"key": "uwb", "name": "UWB"});
    let (status, answer) = send(&app, Method::POST, "/v1/projects", Some(project)).await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    let near_4 = 4 * MIB - 1024;
    for (title, body) in [
        ("one", long_text(MIB + MIB / 2, "zebra")),
        ("two", long_text(near_4, "yak")),
        ("three", "short".to_owned()),
    ] {
        let task = json!({"project": "uwb", "title": title, "body": body});
        let (status, answer) = send(&app, Method::POST, "/v1/tasks", Some(task)).await;
        assert_eq!(status, StatusCode::CREATED, "{title}: {answer}");
    }
    let edit = json!({"body": long_text(MIB + MIB / 2, "walrus")});
    let (status, answer) = send(&app, Method::PATCH, "/v1/tasks/uwb-3", Some(edit)).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    for (task, body) in [
        ("uwb-3", long_text(MIB + MIB / 2, "otter")),
        ("uwb-1", long_text(near_4, "lynx")),
    ] {
        let note = json!({"kind": "progress", "body": body});
        let uri = format!("/v1/tasks/{task}/notes");
        let (status, answer) = send(&app, Method::POST, &uri, Some(note)).await;
        assert_eq!(status, StatusCode::CREATED, "{task}: {answer}");
    }

    for (word, task, matched) in [
        ("zebra", "uwb-1", json!(["body"])),
        ("yak", "uwb-2", json!(["body"])),
        ("walrus", "uwb-3", json!(["body"])),
        ("otter", "uwb-3", json!(["notes"])),
        ("lynx", "uwb-1", json!(["notes"])),
        ("the reaper zebra lynx", "uwb-1", json!(["body", "notes"])),
    ] {
        let uri = format!("/v1/search?project=uwb&q={}", word.replace(' ', "+"));
        let (status, answer) = send(&app, Method::GET, &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{word}: {answer}");
        let hits: Vec<(&Value, &Value)> = answer["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| (&hit["task"]["id"], &hit["matched"]))
            .collect();
        assert_eq!(hits, [(&json!(task), &matched)], "{word}");
    }
    let (status, answer) = send(&app, Method::GET, "/v1/search?project=uwb&q=quokka", None).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["hits"], json!([]));
}
