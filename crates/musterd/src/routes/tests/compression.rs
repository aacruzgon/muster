//! Compression of the API, both ways, through the whole router (docs/cli-and-api.md,
//! "Compression").

use std::io::{Read as _, Write as _};

use super::*;
use crate::compression::frames;

fn zstd(bytes: &[u8]) -> Vec<u8> {
    zstd::bulk::compress(bytes, 0).unwrap()
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

fn gunzip(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(bytes)
        .read_to_end(&mut out)
        .unwrap();
    out
}

/// A new task whose body makes every answer that shows it well over 1 KiB.
async fn long_task(app: &App) -> TaskId {
    let reply = app
        .post(
            "/tasks",
            &json!({"project": "uwb", "title": "long", "body": "word ".repeat(1000)}),
        )
        .await;
    reply.expect(StatusCode::CREATED);
    reply.json()["id"].as_str().unwrap().parse().unwrap()
}

/// A `POST /tasks` of `body`, said to be in `coding`.
fn create(app: &App, coding: &str, body: Vec<u8>) -> Req {
    Req::new(Method::Post, "/tasks")
        .bytes(body)
        .header("content-encoding", coding)
        .key(&app.fresh_key())
}

fn content_encoding(reply: &Reply) -> Option<&str> {
    reply
        .headers
        .get(header::CONTENT_ENCODING)
        .map(|v| v.to_str().unwrap())
}

/// Every header but the request's id, which differs from one request to the next.
fn headers_of(reply: &Reply) -> HeaderMap {
    let mut headers = reply.headers.clone();
    headers.remove("x-request-id");
    headers
}

#[tokio::test]
async fn a_zstd_or_gzip_body_writes_what_the_plain_one_would() {
    let app = App::new();
    app.project().await;
    let task = json!({"project": "uwb", "title": "compressed", "body": "word ".repeat(1000)});
    let plain = task.to_string().into_bytes();
    for (coding, body) in [
        ("zstd", zstd(&plain)),
        ("gzip", gzip(&plain)),
        ("x-gzip", gzip(&plain)),
        ("identity", plain.clone()),
    ] {
        let key = app.fresh_key();
        let request = Req::new(Method::Post, "/tasks")
            .bytes(body)
            .header("content-encoding", coding)
            .key(&key);
        let first = app.send(request).await;
        first.expect(StatusCode::CREATED);
        assert_eq!(first.json()["body"], task["body"], "{coding}");
        // The same write sent uncompressed is a repeat of it, as the CLI's retry is.
        let again = app
            .send(Req::write(Method::Post, "/tasks", &task).key(&key))
            .await;
        again.expect(StatusCode::CREATED);
        assert_eq!(again.bytes, first.bytes, "{coding}");
    }
}

#[tokio::test]
async fn a_few_kilobytes_that_expand_past_the_cap_are_413() {
    let app = App::new();
    app.project().await;
    let bomb = frames::bomb(1024);
    assert!(bomb.len() < 5 << 10);
    let reply = app.send(create(&app, "zstd", bomb)).await;
    let problem = reply.expect_problem(ExitCode::BadInput);
    assert_eq!(problem.status(), 413);
    assert_eq!(problem.kind(), "https://muster.local/errors/too-large");
}

#[tokio::test]
async fn a_zstd_window_over_8_mib_is_413() {
    let app = App::new();
    app.project().await;
    let task = br#"{"project":"uwb","title":"window"}"#;
    let reply = app
        .send(create(
            &app,
            "zstd",
            frames::raw(frames::WINDOW_8_MIB, task),
        ))
        .await;
    reply.expect(StatusCode::CREATED);
    let reply = app
        .send(create(
            &app,
            "zstd",
            frames::raw(frames::WINDOW_16_MIB, task),
        ))
        .await;
    assert_eq!(reply.expect_problem(ExitCode::BadInput).status(), 413);
}

#[tokio::test]
async fn a_body_over_the_cap_is_413_compressed_or_not() {
    let app = App::new();
    app.project().await;
    let over = vec![b' '; (4 << 20) + 1];
    let plain = Req::new(Method::Post, "/tasks")
        .bytes(over.clone())
        .key(&app.fresh_key());
    for request in [
        plain,
        create(&app, "gzip", gzip(&over)),
        create(&app, "zstd", zstd(&over)),
        // More arriving than any body within the cap compresses to.
        create(&app, "zstd", vec![0; 5 << 20]),
    ] {
        let reply = app.send(request).await;
        assert_eq!(reply.expect_problem(ExitCode::BadInput).status(), 413);
    }
}

#[tokio::test]
async fn an_unknown_encoding_is_415_and_names_the_ones_taken() {
    let app = App::new();
    app.project().await;
    let task = br#"{"project":"uwb","title":"unread"}"#.to_vec();
    for coding in ["br", "deflate", "gzip, zstd"] {
        let reply = app.send(create(&app, coding, task.clone())).await;
        let problem = reply.expect_problem(ExitCode::BadInput);
        assert_eq!(problem.status(), 415, "{coding}");
        assert_eq!(
            problem.kind(),
            "https://muster.local/errors/unsupported-encoding"
        );
        assert_eq!(reply.headers[header::ACCEPT_ENCODING], "zstd, gzip");
    }
    assert_eq!(
        app.get("/tasks/uwb-1").await.status,
        StatusCode::NOT_FOUND,
        "nothing was written"
    );
    // A caller without a token learns only that.
    let mut request = create(&app, "br", task);
    request.token = None;
    let reply = app.send(request).await;
    reply.expect_problem(ExitCode::Unauthorized);
}

#[tokio::test]
async fn a_codings_name_is_matched_in_any_case_and_only_one_coding_is_taken() {
    let app = App::new();
    app.project().await;
    let task = json!({"project": "uwb", "title": "case"})
        .to_string()
        .into_bytes();
    for (coding, body) in [
        ("ZSTD", zstd(&task)),
        ("Gzip", gzip(&task)),
        ("IDENTITY", task.clone()),
    ] {
        app.send(create(&app, coding, body))
            .await
            .expect(StatusCode::CREATED);
    }
    // Stacked codings, in one header or two, and names the docs don't give.
    let stacked = zstd(&gzip(&task));
    for coding in ["gzip, zstd", "zstd,zstd", "identity, zstd", "*"] {
        let reply = app.send(create(&app, coding, stacked.clone())).await;
        assert_eq!(
            reply.expect_problem(ExitCode::BadInput).status(),
            415,
            "{coding}"
        );
    }
    let twice = create(&app, "gzip", stacked).header("content-encoding", "zstd");
    assert_eq!(
        app.send(twice)
            .await
            .expect_problem(ExitCode::BadInput)
            .status(),
        415
    );
}

#[tokio::test]
async fn a_compressed_body_that_is_not_json_is_bad_input() {
    let app = App::new();
    app.project().await;
    for (coding, body) in [("zstd", zstd(b"{not json")), ("gzip", gzip(b"\xff\xfe"))] {
        let reply = app.send(create(&app, coding, body)).await;
        assert_eq!(
            reply.expect_problem(ExitCode::BadInput).status(),
            422,
            "{coding}"
        );
    }
}

#[tokio::test]
async fn a_long_answer_is_compressed_as_the_request_asks() {
    let app = App::new();
    app.project().await;
    let id = long_task(&app).await;
    let path = format!("/tasks/{id}");
    let plain = app.get(&path).await;
    plain.expect(StatusCode::OK);
    assert!(plain.bytes.len() > 1024);
    assert_eq!(content_encoding(&plain), None);
    assert!(!plain.headers.contains_key(header::VARY));

    for (asked, coding) in [
        ("zstd", "zstd"),
        ("gzip, zstd", "zstd"),
        ("gzip, zstd;q=0.5", "zstd"),
        ("gzip", "gzip"),
        ("br, gzip, deflate", "gzip"),
    ] {
        let reply = app
            .send(Req::get(&path).header("accept-encoding", asked))
            .await;
        reply.expect(StatusCode::OK);
        assert_eq!(content_encoding(&reply), Some(coding), "{asked}");
        assert_eq!(reply.headers[header::VARY], "accept-encoding");
        assert!(reply.bytes.len() < plain.bytes.len() / 2);
        let bytes = if coding == "zstd" {
            zstd::stream::decode_all(&reply.bytes[..]).unwrap()
        } else {
            gunzip(&reply.bytes)
        };
        assert_eq!(bytes, plain.bytes, "{asked}");
    }
    // Offering neither is as good as offering nothing, `identity;q=0` included.
    for asked in ["br", "identity;q=0"] {
        let reply = app
            .send(Req::get(&path).header("accept-encoding", asked))
            .await;
        reply.expect(StatusCode::OK);
        assert_eq!(reply.bytes, plain.bytes, "{asked}");
        assert_eq!(headers_of(&reply), headers_of(&plain), "{asked}");
    }
}

#[tokio::test]
async fn a_short_answer_is_the_same_bytes_whatever_is_asked() {
    let app = App::new();
    app.project().await;
    let id = app.task("short").await;
    let path = format!("/tasks/{id}");
    let plain = app.get(&path).await;
    plain.expect(StatusCode::OK);
    assert!(plain.bytes.len() <= 1024);
    let reply = app
        .send(Req::get(&path).header("accept-encoding", "zstd, gzip"))
        .await;
    assert_eq!(reply.bytes, plain.bytes);
    assert_eq!(headers_of(&reply), headers_of(&plain));
}

#[tokio::test]
async fn a_claims_answer_is_never_compressed_a_repeat_included() {
    let app = App::new();
    app.project().await;
    let first = long_task(&app).await;
    long_task(&app).await;
    for path in [format!("/tasks/{first}/claim"), "/claims".to_owned()] {
        let claim = Req::write(Method::Post, &path, &json!({}))
            .header("accept-encoding", "zstd, gzip")
            .key(&app.fresh_key());
        let granted = app.send(claim.clone()).await;
        let repeated = app.send(claim).await;
        assert_eq!(repeated.bytes, granted.bytes, "{path}");
        for reply in [&granted, &repeated] {
            reply.expect(StatusCode::OK);
            assert_eq!(content_encoding(reply), None, "{path}");
            assert!(reply.json()["token"].is_string(), "{path}");
        }
    }
}
