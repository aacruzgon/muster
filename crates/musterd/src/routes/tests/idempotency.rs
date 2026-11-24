//! `Idempotency-Key`: replay, reuse, and the request hash behind them.

use axum::http::{Method as HttpMethod, StatusCode, Uri};
use muster_api::Method;
use muster_core::{AgentId, ExitCode};
use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, RngAlgorithm, RngSeed, TestRunner};
use serde_json::{Map, Value, json};

use super::{App, Req, agent};
use crate::routes::support::{canonical_json, idempotency_key, request_hash};

fn create(app_key: &str, title: &str) -> Req {
    Req::write(
        Method::Post,
        "/tasks",
        &json!({"project": "uwb", "title": title}),
    )
    .key(app_key)
}

/// How many commits the whole change feed holds.
async fn feed_len(app: &App) -> usize {
    use muster_store::Store as _;
    app.store
        .changes_since(
            muster_core::Versionstamp::ZERO,
            core::num::NonZeroU32::new(1000).unwrap(),
        )
        .await
        .unwrap()
        .len()
}

#[tokio::test]
async fn a_repeat_of_a_write_gets_the_first_answer_back_unchanged_and_writes_nothing() {
    let app = App::new();
    app.project().await;
    let first = app.send(create("\"same\"", "Once")).await;
    first.expect(StatusCode::CREATED);
    let events_before = feed_len(&app).await;
    let again = app.send(create("\"same\"", "Once")).await;
    assert_eq!(again.status, first.status);
    assert_eq!(again.bytes, first.bytes, "byte for byte");
    assert_eq!(
        again.headers[axum::http::header::CONTENT_TYPE],
        first.headers[axum::http::header::CONTENT_TYPE]
    );
    assert_eq!(
        app.get("/tasks").await.json()["tasks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(feed_len(&app).await, events_before);
}

#[tokio::test]
async fn a_replayed_claim_returns_the_same_token_and_does_not_claim_again() {
    let app = App::new();
    app.project().await;
    let task = app.task("Work").await;
    let claim = || {
        Req::write(
            Method::Post,
            &format!("/tasks/{task}/claim"),
            &json!({"lease": "5m"}),
        )
        .key("\"claim-1\"")
    };
    let first = app.send(claim()).await;
    first.expect(StatusCode::OK);
    app.advance(jiff::SignedDuration::from_mins(2));
    let again = app.send(claim()).await;
    assert_eq!(
        again.bytes, first.bytes,
        "the lost answer comes back with its token"
    );
    assert_eq!(
        app.get(&format!("/tasks/{task}")).await.json()["task"]["claim_epoch"],
        1
    );
}

#[tokio::test]
async fn the_same_key_for_another_request_is_refused_422_exit_1() {
    let app = App::new();
    app.project().await;
    app.send(create("\"k\"", "First"))
        .await
        .expect(StatusCode::CREATED);
    // Another body, another path, another method: each is another request.
    let other_body = app.send(create("\"k\"", "Second")).await;
    assert_eq!(other_body.status, StatusCode::UNPROCESSABLE_ENTITY);
    let problem = other_body.expect_problem(ExitCode::BadInput);
    assert!(
        problem.detail().contains("idempotency"),
        "{}",
        problem.detail()
    );
    let other_path = app
        .send(Req::write(Method::Post, "/projects", &json!({"key": "x", "name": "X"})).key("\"k\""))
        .await;
    other_path.expect_problem(ExitCode::BadInput);
    let other_method = app
        .send(Req::write(Method::Patch, "/tasks/uwb-1", &json!({"title": "First"})).key("\"k\""))
        .await;
    other_method.expect_problem(ExitCode::BadInput);
    // Nothing the refused requests asked for happened.
    assert_eq!(
        app.get("/tasks").await.json()["tasks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        app.get("/projects").await.json()["projects"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn a_key_belongs_to_its_agent_and_a_query_is_part_of_the_request() {
    let app = App::new();
    app.project().await;
    app.send(create("\"k\"", "A"))
        .await
        .expect(StatusCode::CREATED);
    // Another agent, even of the same machine, uses the key for its own request.
    let other = app.send(create("\"k\"", "B").agent("mac:w2")).await;
    other.expect(StatusCode::CREATED);
    let debian = app.send(create("\"k\"", "C").debian("debian:w1")).await;
    debian.expect(StatusCode::CREATED);
    assert_eq!(
        app.get("/tasks").await.json()["tasks"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    // The same agent's repeat is its own.
    assert_eq!(
        app.send(create("\"k\"", "B").agent("mac:w2")).await.bytes,
        other.bytes
    );
}

#[tokio::test]
async fn the_same_request_with_its_fields_in_another_order_is_a_repeat() {
    let app = App::new();
    app.project().await;
    let one = Req::new(Method::Post, "/tasks")
        .raw(r#"{"project":"uwb","title":"T","labels":["b","a"],"priority":2}"#)
        .key("\"order\"");
    let other = Req::new(Method::Post, "/tasks")
        .raw("{ \"priority\": 2,\n \"labels\": [\"b\", \"a\"], \"title\": \"T\", \"project\": \"uwb\" }")
        .key("\"order\"");
    let first = app.send(one).await;
    first.expect(StatusCode::CREATED);
    let second = app.send(other).await;
    assert_eq!(second.bytes, first.bytes);
    assert_eq!(
        app.get("/tasks").await.json()["tasks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    // Array order is part of a request, as it is of what the request means.
    let different = Req::new(Method::Post, "/tasks")
        .raw(r#"{"project":"uwb","title":"T","labels":["b","a"],"acceptance":["x","y"],"priority":2}"#)
        .key("\"order\"");
    app.send(different).await.expect_problem(ExitCode::BadInput);
}

#[tokio::test]
async fn a_refused_write_stores_no_answer_so_the_fixed_request_runs() {
    let app = App::new();
    let missing_project = app.send(create("\"retry\"", "T")).await;
    missing_project.expect_problem(ExitCode::NotFound);
    app.project().await;
    // The same key, the same request: the first never ran, so this one does.
    app.send(create("\"retry\"", "T"))
        .await
        .expect(StatusCode::CREATED);
    assert_eq!(app.store.request_count(), 2, "the project's and the task's");
}

#[tokio::test]
async fn a_write_needs_one_quoted_key_of_the_documented_form() {
    let app = App::new();
    app.project().await;
    let post = |keys: &[&str]| {
        let mut req = Req::write(
            Method::Post,
            "/tasks",
            &json!({"project": "uwb", "title": "T"}),
        );
        for key in keys {
            req = req.key(key);
        }
        req
    };
    // Missing, repeated, unquoted, empty, with a space, over 128 characters, bad escapes.
    let too_long = format!("\"{}\"", "k".repeat(129));
    for keys in [
        vec![],
        vec!["\"a\"", "\"b\""],
        vec!["unquoted"],
        vec!["\"\""],
        vec!["\"a b\""],
        vec![too_long.as_str()],
        vec!["\"a\\nb\""],
        vec!["\"a\"b\""],
        vec!["\"unterminated"],
        vec!["'single'"],
    ] {
        let reply = app.send(post(&keys)).await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{keys:?}");
        reply.expect_problem(ExitCode::BadInput);
    }
    assert_eq!(app.get("/tasks").await.json()["tasks"], json!([]));
    // The longest key, and an escaped quote and backslash, are fine.
    let longest = format!("\"{}\"", "k".repeat(128));
    app.send(post(&[longest.as_str()]))
        .await
        .expect(StatusCode::CREATED);
    app.send(post(&[r#""a\"b\\c""#]))
        .await
        .expect(StatusCode::CREATED);
}

#[tokio::test]
async fn reads_need_no_key() {
    let app = App::new();
    app.get("/projects").await.expect(StatusCode::OK);
}

// ---- The hash ------------------------------------------------------------------------

fn hash(method: &HttpMethod, uri: &str, who: &AgentId, body: &Value) -> [u8; 32] {
    request_hash(method, &uri.parse::<Uri>().unwrap(), who, body).0
}

/// JSON values of the shapes a body has: nested objects and arrays of strings, integers,
/// booleans and nulls.
fn json_values() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i32>().prop_map(|n| json!(n)),
        "[a-z \"\\\\]{0,6}".prop_map(Value::String),
    ];
    leaf.prop_recursive(3, 24, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
            prop::collection::vec(("[a-z]{1,4}", inner), 0..4)
                .prop_map(|pairs| Value::Object(pairs.into_iter().collect())),
        ]
    })
}

/// A small deterministic generator, so a shuffle replays from its seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*; the seed is never zero.
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn bool(&mut self) -> bool {
        self.next() & 1 == 1
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = usize::try_from(self.next() % (i as u64 + 1)).unwrap();
            items.swap(i, j);
        }
    }
}

/// The text of `value` with every object's fields in a random order, and random spacing.
fn shuffled(value: &Value, rng: &mut Rng) -> String {
    match value {
        Value::Array(items) => {
            let parts: Vec<_> = items.iter().map(|item| shuffled(item, rng)).collect();
            format!("[{}]", parts.join(if rng.bool() { "," } else { " ,\n" }))
        }
        Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            rng.shuffle(&mut entries);
            let parts: Vec<_> = entries
                .into_iter()
                .map(|(key, item)| {
                    format!("{}:{}", Value::String(key.clone()), shuffled(item, rng))
                })
                .collect();
            format!(
                "{{ {} }}",
                parts.join(if rng.bool() { "," } else { " ,\t" })
            )
        }
        scalar => scalar.to_string(),
    }
}

fn seeded() -> TestRunner {
    TestRunner::new(ProptestConfig {
        cases: 256,
        rng_algorithm: RngAlgorithm::ChaCha,
        rng_seed: RngSeed::Fixed(0x1d3a_2026_1124),
        failure_persistence: None,
        ..ProptestConfig::default()
    })
}

#[test]
fn the_request_hash_is_stable_under_field_order_and_spacing() {
    let who = agent("mac:w1");
    seeded()
        .run(&(json_values(), any::<u64>()), |(value, seed)| {
            let text = shuffled(&value, &mut Rng(seed | 1));
            let reparsed: Value = serde_json::from_str(&text).unwrap();
            prop_assert_eq!(&reparsed, &value);
            prop_assert_eq!(
                hash(&HttpMethod::POST, "/v1/tasks", &who, &reparsed),
                hash(&HttpMethod::POST, "/v1/tasks", &who, &value)
            );
            prop_assert_eq!(canonical_json(&reparsed), canonical_json(&value));
            Ok(())
        })
        .unwrap();
}

#[test]
fn the_request_hash_tells_apart_requests_that_differ_in_any_part() {
    let who = agent("mac:w1");
    let body = json!({"a": 1, "b": [1, 2]});
    let base = hash(&HttpMethod::POST, "/v1/tasks", &who, &body);
    for other in [
        hash(&HttpMethod::PATCH, "/v1/tasks", &who, &body),
        hash(&HttpMethod::POST, "/v1/tasks/", &who, &body),
        hash(&HttpMethod::POST, "/v1/tasks?x=1", &who, &body),
        hash(&HttpMethod::POST, "/v1/tasks", &agent("mac:w2"), &body),
        hash(&HttpMethod::POST, "/v1/tasks", &agent("debian:w1"), &body),
        hash(
            &HttpMethod::POST,
            "/v1/tasks",
            &who,
            &json!({"a": 1, "b": [2, 1]}),
        ),
        hash(
            &HttpMethod::POST,
            "/v1/tasks",
            &who,
            &json!({"a": 1, "b": [1, 2], "c": null}),
        ),
        hash(
            &HttpMethod::POST,
            "/v1/tasks",
            &who,
            &json!({"a": "1", "b": [1, 2]}),
        ),
    ] {
        assert_ne!(other, base);
    }
    // Where one part ends and the next begins is part of the input.
    let split = |path: &str, query: &str| {
        let uri: Uri = format!("{path}?{query}").parse().unwrap();
        request_hash(&HttpMethod::POST, &uri, &who, &body).0
    };
    assert_ne!(split("/v1/a", "b"), split("/v1/ab", ""));
}

#[test]
fn the_request_hash_differs_for_any_two_different_bodies() {
    let who = agent("mac:w1");
    seeded()
        .run(&(json_values(), json_values()), |(a, b)| {
            let same = canonical_json(&a) == canonical_json(&b);
            prop_assert_eq!(
                hash(&HttpMethod::POST, "/v1/x", &who, &a)
                    == hash(&HttpMethod::POST, "/v1/x", &who, &b),
                same
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn any_key_quoted_with_escapes_reads_back_as_itself() {
    seeded()
        .run(&"[!-~]{1,128}", |key| {
            let quoted: String = std::iter::once('"')
                .chain(key.chars().flat_map(|c| {
                    if c == '"' || c == '\\' {
                        vec!['\\', c]
                    } else {
                        vec![c]
                    }
                }))
                .chain(std::iter::once('"'))
                .collect();
            let mut headers = axum::http::HeaderMap::new();
            headers.insert("idempotency-key", quoted.parse().unwrap());
            let parsed = idempotency_key(&headers).unwrap();
            prop_assert_eq!(parsed.as_str(), key.as_str());
            Ok(())
        })
        .unwrap();
}

#[test]
fn canonical_json_sorts_keys_without_touching_arrays() {
    let value: Value =
        serde_json::from_str(r#"{"b":[3,{"z":1,"a":2}],"a":"x\"y","c":null}"#).unwrap();
    assert_eq!(
        canonical_json(&value),
        r#"{"a":"x\"y","b":[3,{"a":2,"z":1}],"c":null}"#
    );
    let mut map = Map::new();
    map.insert("k".into(), json!(true));
    assert_eq!(canonical_json(&Value::Object(map)), r#"{"k":true}"#);
}

// ---- The typed request ----------------------------------------------------------------

/// The hash of `body` as `B` would be read, at `uri`.
fn typed_hash<B>(uri: &str, body: &Value) -> Result<[u8; 32], String>
where
    B: serde::de::DeserializeOwned + serde::Serialize,
{
    let (_, typed) = crate::routes::support::typed::<B>(body.clone())
        .map_err(|e| e.problem().detail().to_owned())?;
    Ok(hash(&HttpMethod::POST, uri, &agent("mac:w1"), &typed))
}

/// Spellings of one lease of `secs` seconds that `Lease` reads.
fn lease_spellings(secs: u32) -> Vec<String> {
    let mut spellings = vec![
        format!("{secs}s"),
        format!("{secs} seconds"),
        format!("PT{secs}S"),
    ];
    if secs.is_multiple_of(60) {
        spellings.push(format!("{}m", secs / 60));
    }
    if secs.is_multiple_of(3600) {
        spellings.push(format!("{}h", secs / 3600));
    }
    spellings
}

#[test]
fn requests_that_mean_the_same_hash_the_same() {
    use muster_api::{ClaimBody, CreateTaskBody, NextClaimBody};
    seeded()
        .run(
            &(1_u32..=86_400, any::<bool>(), 0_u8..=4, any::<u64>()),
            |(secs, with_project, priority, seed)| {
                // A lease in any of its spellings is one lease.
                let spellings = lease_spellings(secs);
                let first = typed_hash::<ClaimBody>(
                    "/v1/tasks/uwb-1/claim",
                    &json!({"lease": spellings[0]}),
                )
                .unwrap();
                for spelling in &spellings[1..] {
                    prop_assert_eq!(
                        typed_hash::<ClaimBody>(
                            "/v1/tasks/uwb-1/claim",
                            &json!({"lease": spelling})
                        )
                        .unwrap(),
                        first,
                        "{}",
                        spelling
                    );
                }
                // Another lease is another request.
                let other = if secs == 86_400 { secs - 1 } else { secs + 1 };
                prop_assert_ne!(
                    typed_hash::<ClaimBody>(
                        "/v1/tasks/uwb-1/claim",
                        &json!({"lease": format!("{other}s")})
                    )
                    .unwrap(),
                    first
                );

                // Absent and `null` are one thing, and so are a default and its absence.
                let project = if with_project {
                    json!("uwb")
                } else {
                    Value::Null
                };
                let mut absent = Map::new();
                if with_project {
                    absent.insert("project".into(), project.clone());
                }
                let absent = Value::Object(absent);
                let nulls = json!({"project": project, "lease": null, "labels": []});
                prop_assert_eq!(
                    typed_hash::<NextClaimBody>("/v1/claims", &absent).unwrap(),
                    typed_hash::<NextClaimBody>("/v1/claims", &nulls).unwrap()
                );

                // A set of labels in any order is one set; a number is its type.
                let mut labels = vec!["a", "b", "c"];
                Rng(seed | 1).shuffle(&mut labels);
                let task = |labels: &[&str], priority: Value| {
                    json!({"project": "uwb", "title": "T", "labels": labels,
                           "priority": priority, "parent": null})
                };
                let sorted = typed_hash::<CreateTaskBody>(
                    "/v1/tasks",
                    &json!({"project": "uwb", "title": "T", "labels": ["a", "b", "c"],
                            "priority": priority}),
                )
                .unwrap();
                prop_assert_eq!(
                    typed_hash::<CreateTaskBody>("/v1/tasks", &task(&labels, json!(priority)))
                        .unwrap(),
                    sorted
                );
                // A priority is a whole number, so `2.0` isn't one, and is refused rather than
                // taken as another request.
                let float = typed_hash::<CreateTaskBody>(
                    "/v1/tasks",
                    &task(&labels, json!(f64::from(priority))),
                );
                prop_assert!(float.is_err(), "{:?}", float);
                Ok(())
            },
        )
        .unwrap();
}

#[test]
fn a_query_is_hashed_decoded_and_in_order() {
    let who = agent("mac:w1");
    let body = json!({});
    let at = |uri: &str| hash(&HttpMethod::DELETE, uri, &who, &body);
    assert_eq!(
        at("/v1/subscriptions/mac:a?project=uwb"),
        at("/v1/subscriptions/mac:a?project=%75wb")
    );
    assert_eq!(at("/v1/x?a=1&b=2"), at("/v1/x?b=2&a=1"));
    assert_ne!(
        at("/v1/subscriptions/mac:a?project=uwb"),
        at("/v1/subscriptions/mac:a?project=pj")
    );
    assert_ne!(
        at("/v1/subscriptions/mac:a"),
        at("/v1/subscriptions/mac:a?project=uwb")
    );
}

#[tokio::test]
async fn a_retry_that_spells_the_same_request_another_way_gets_the_first_answer() {
    let app = App::new();
    app.project().await;
    let task = app.task("Work").await;
    let claim = |body: Value| {
        Req::write(Method::Post, &format!("/tasks/{task}/claim"), &body).key("\"spelt\"")
    };
    let first = app.send(claim(json!({"lease": "15m"}))).await;
    first.expect(StatusCode::OK);
    for body in [json!({"lease": "900s"}), json!({"lease": "PT15M"})] {
        let again = app.send(claim(body)).await;
        assert_eq!(again.bytes, first.bytes, "{}", again.text());
    }
    // A request that means another lease is another request.
    app.send(claim(json!({"lease": "16m"})))
        .await
        .expect_problem(ExitCode::BadInput);
    // Absent and null: the default lease either way.
    let next = |body: Value| Req::write(Method::Post, "/claims", &body).key("\"next\"");
    let task2 = app.task("More").await;
    let first = app.send(next(json!({}))).await;
    first.expect(StatusCode::OK);
    assert_eq!(first.json()["task"], task2.to_string());
    let again = app
        .send(next(json!({"project": null, "lease": null, "labels": []})))
        .await;
    assert_eq!(again.bytes, first.bytes, "{}", again.text());
}
