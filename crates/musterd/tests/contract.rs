//! API contract tests against `openapi.yaml` (roadmap T3; ADR 0002).
//!
//! Every operation declared in the committed OpenAPI 3.2.0 specification is exercised
//! against a running `musterd` HTTP server over a real loopback TCP socket (`MemStore` +
//! `MemClock`). Every response — status code, declared headers, media type, body, error
//! problem details, and streamed item schemas — is validated directly against the parsed
//! `openapi.yaml` using `jsonschema` (Draft 2020-12, with format assertions enabled).
//!
//! # Guarantees
//!
//! - **Undeclared responses fail:** a status code not declared on the operation (or an error
//!   status outside the documented `Problem` set), a wrong `Content-Type`, a non-empty body
//!   on `204`, a missing version/error header, or any JSON Schema violation fails validation.
//! - **Completeness:** `every_spec_operation_is_covered_and_validated` enumerates every
//!   operation in `openapi.yaml` and fails if any operation was not exercised and validated,
//!   so a newly added endpoint cannot skip contract testing.
//! - **Planned operations:** live `200` cases for future roadmap work are marked
//!   `#[ignore = "not built yet (roadmap …)"]`. The active suite validates their auth/error
//!   paths and streamed item schemas.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::BodyExt as _;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use jsonschema::{Registry, Resource, Validator};
use muster_store::Store as _;
use muster_testkit::mem::{MemClock, MemStore};
use musterd::auth::{Auth, FixedPeers, MachineTokens, TokenHash, UserId};
use musterd::config::Config;
use musterd::{AppState, ClockState, serve};
use serde_json::{Map, Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

/// Synthetic base URI under which the parsed `openapi.yaml` document is registered for
/// `$ref` resolution in `jsonschema`.
const SPEC_URI: &str = "urn:muster:openapi";

/// Every HTTP method key an OpenAPI 3.2 Path Item Object may hold.
const METHOD_KEYS: [&str; 9] = [
    "get", "put", "post", "delete", "options", "head", "patch", "trace", "query",
];

/// Operations declared in `openapi.yaml` whose `2xx` handlers are not yet implemented in
/// `musterd` (Phase 2/3/4). Their live `200` tests are marked `#[ignore = "not built yet (roadmap …)"]`
/// below; their auth and current `Problem` responses are still validated in the active suite.
///
/// The procedure operations are built, and `MemStore`, which this suite runs over, keeps no
/// runs: here a body with nothing in it is refused, and a read answers 503. Their `200`s are
/// validated over SurrealDB, by `tests/procedures.rs`.
///
/// Each entry is `(operationId, current_http_status, roadmap_note)`.
const UNIMPLEMENTED_SUCCESS: [(&str, u16, &str); 11] = [
    ("listEvents", 503, "stub in routes/later.rs (roadmap R4)"),
    ("defineProcedure", 422, "not in MemStore"),
    ("getProcedure", 503, "not in MemStore"),
    ("listProcedures", 503, "not in MemStore"),
    ("reportStep", 422, "not in MemStore"),
    ("checkGate", 503, "not in MemStore"),
    ("raiseDecision", 422, "not in MemStore"),
    ("answerDecision", 422, "not in MemStore"),
    ("listRuns", 503, "not in MemStore"),
    ("startProcedure", 422, "not in MemStore"),
    ("detachProcedure", 422, "not in MemStore"),
];

/// Valid `(http_status, problem_code, slug, title)` combinations documented in
/// `components.responses.Problem` and `docs/cli-and-api.md`.
const PROBLEM_TABLE: [(u16, u64, &str, &str); 11] = [
    (422, 1, "bad-input", "Bad input or a refused rule"),
    (404, 2, "not-found", "Not found"),
    (409, 3, "already-claimed", "Already claimed"),
    (409, 4, "lease-lost", "Lease lost"),
    (503, 5, "busy", "Busy, retry later"),
    (503, 6, "unreachable", "Database unreachable"),
    (426, 7, "version-mismatch", "Version mismatch"),
    (401, 8, "unauthorized", "Not authorized"),
    (500, 9, "internal", "Internal error"),
    (413, 1, "too-large", "Request body too large"),
    (
        415,
        1,
        "unsupported-encoding",
        "Unsupported content encoding",
    ),
];

// ---- OpenAPI 3.2.0 Spec Loader & Validator ------------------------------------------

/// One operation extracted from `openapi.yaml`.
#[derive(Debug, Clone)]
struct SpecOperation {
    method: String,
    path: String,
    /// JSON Pointer into `openapi.yaml`, e.g. `/paths/~1v1~1tasks/post`.
    pointer: String,
}

impl SpecOperation {
    fn request(&self) -> Req {
        let path = self
            .path
            .replace("{id}", "uwb-1")
            .replace("{kind}", "blocks")
            .replace("{to}", "uwb-2")
            .replace("{key}", "uwb")
            .replace("{name}", "pr")
            .replace("{step}", "build")
            .replace("{n}", "1")
            .replace("{address}", "mac%3Aw1");
        Req::new(Method::from_bytes(self.method.as_bytes()).unwrap(), path)
    }
}

/// The parsed `openapi.yaml` document and its compiled JSON Schema 2020-12 validators.
struct OpenApiContract {
    doc: Value,
    operations: BTreeMap<String, SpecOperation>,
    /// Pre-compiled validators keyed by JSON Pointer inside `openapi.yaml`.
    validators: BTreeMap<String, Validator>,
}

static CONTRACT: LazyLock<OpenApiContract> = LazyLock::new(OpenApiContract::load);

impl OpenApiContract {
    /// Reads and parses the repository's `openapi.yaml` and compiles every response,
    /// item, content, request-body, and header schema it declares under Draft 2020-12.
    fn load() -> Self {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../openapi.yaml");
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        assert_eq!(
            text.lines().next(),
            Some("openapi: 3.2.0"),
            "openapi.yaml must declare OpenAPI 3.2.0 on its first line"
        );
        let doc: Value = yaml_serde::from_str(&text)
            .unwrap_or_else(|e| panic!("failed to parse openapi.yaml as YAML: {e}"));
        assert_eq!(doc["openapi"], "3.2.0", "openapi version mismatch");

        // Verify the documented Problem status table agrees with `components.responses.Problem`.
        let problem_desc = doc
            .pointer("/components/responses/Problem/description")
            .and_then(Value::as_str)
            .expect("components.responses.Problem must have a description");
        for (status, code, _, title) in PROBLEM_TABLE {
            let entry = format!("{status} (code {code}, {title})");
            assert!(
                problem_desc.contains(&entry),
                "openapi.yaml Problem description missing {entry:?}: {problem_desc}"
            );
        }

        // Discover every operation in `paths`.
        let mut operations = BTreeMap::new();
        let paths = doc["paths"]
            .as_object()
            .expect("openapi.yaml must define paths");
        for (raw_path, item) in paths {
            let item_obj = item
                .as_object()
                .unwrap_or_else(|| panic!("{raw_path}: path item must be an object"));
            for (key, op) in item_obj {
                assert!(
                    METHOD_KEYS.contains(&key.as_str()),
                    "{raw_path}: unexpected path item key {key}"
                );
                let id = op["operationId"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{key} {raw_path}: missing operationId"))
                    .to_owned();
                let pointer = format!("/paths/{}/{key}", escape_pointer(raw_path));
                let prev = operations.insert(
                    id.clone(),
                    SpecOperation {
                        method: key.to_ascii_uppercase(),
                        path: raw_path.clone(),
                        pointer,
                    },
                );
                assert!(prev.is_none(), "duplicate operationId {id} in openapi.yaml");
            }
        }

        let mut contract = Self {
            doc,
            operations,
            validators: BTreeMap::new(),
        };
        contract.compile_all_validators();
        contract
    }

    fn compile_all_validators(&mut self) {
        let mut pointers = BTreeSet::new();

        // Component header schemas.
        if let Some(headers) = self
            .doc
            .pointer("/components/headers")
            .and_then(Value::as_object)
        {
            for name in headers.keys() {
                let ptr = format!("/components/headers/{}/schema", escape_pointer(name));
                if self.doc.pointer(&ptr).is_some() {
                    pointers.insert(ptr);
                }
            }
        }

        // Component response content schemas (e.g. `Problem`).
        if let Some(responses) = self
            .doc
            .pointer("/components/responses")
            .and_then(Value::as_object)
        {
            for name in responses.keys() {
                let resp_ptr = format!("/components/responses/{}", escape_pointer(name));
                self.collect_response_schema_pointers(&resp_ptr, &mut pointers);
            }
        }

        // Every operation's requestBody and responses.
        let op_pointers: Vec<String> = self
            .operations
            .values()
            .map(|op| op.pointer.clone())
            .collect();
        for op_ptr in op_pointers {
            let req_content_ptr = format!("{op_ptr}/requestBody/content");
            self.collect_content_schema_pointers(&req_content_ptr, &mut pointers);

            let responses_ptr = format!("{op_ptr}/responses");
            if let Some(responses) = self.doc.pointer(&responses_ptr).and_then(Value::as_object) {
                let status_keys: Vec<String> = responses.keys().cloned().collect();
                for status in status_keys {
                    let resp_ptr = format!("{responses_ptr}/{}", escape_pointer(&status));
                    self.collect_response_schema_pointers(&resp_ptr, &mut pointers);
                }
            }
        }

        let registry = Registry::new()
            .add(SPEC_URI, Resource::from_contents(self.doc.clone()))
            .expect("register openapi.yaml resource")
            .prepare()
            .expect("prepare openapi.yaml registry");
        for ptr in pointers {
            let compiled = Self::build_validator(&registry, &ptr);
            self.validators.insert(ptr, compiled);
        }
    }

    fn collect_response_schema_pointers(&self, resp_ptr: &str, out: &mut BTreeSet<String>) {
        let Some(resp) = self.doc.pointer(resp_ptr) else {
            return;
        };
        let resolved_ptr = match resp["$ref"].as_str() {
            Some(reference) => reference
                .strip_prefix('#')
                .unwrap_or_else(|| panic!("external $ref not supported: {reference}"))
                .to_owned(),
            None => resp_ptr.to_owned(),
        };
        let content_ptr = format!("{resolved_ptr}/content");
        self.collect_content_schema_pointers(&content_ptr, out);

        // Inline header schemas on the response (if any).
        let headers_ptr = format!("{resolved_ptr}/headers");
        if let Some(headers) = self.doc.pointer(&headers_ptr).and_then(Value::as_object) {
            for (name, hdr) in headers {
                if hdr.get("$ref").is_none() {
                    let ptr = format!("{headers_ptr}/{}/schema", escape_pointer(name));
                    if self.doc.pointer(&ptr).is_some() {
                        out.insert(ptr);
                    }
                }
            }
        }
    }

    fn collect_content_schema_pointers(&self, content_ptr: &str, out: &mut BTreeSet<String>) {
        let Some(content) = self.doc.pointer(content_ptr).and_then(Value::as_object) else {
            return;
        };
        for (media, media_obj) in content {
            let media_ptr = format!("{content_ptr}/{}", escape_pointer(media));
            if media_obj.get("schema").is_some() {
                out.insert(format!("{media_ptr}/schema"));
            }
            if let Some(item_schema) = media_obj.get("itemSchema") {
                let item_ptr = format!("{media_ptr}/itemSchema");
                out.insert(item_ptr.clone());
                // OpenAPI 3.2 SSE: `itemSchema.properties.<field>.contentSchema`
                if let Some(props) = item_schema.get("properties").and_then(Value::as_object) {
                    for (prop_name, prop_schema) in props {
                        if prop_schema.get("contentSchema").is_some() {
                            out.insert(format!(
                                "{item_ptr}/properties/{}/contentSchema",
                                escape_pointer(prop_name)
                            ));
                        }
                    }
                }
            }
        }
    }

    fn build_validator(registry: &Registry<'_>, pointer: &str) -> Validator {
        let fragment = encode_uri_fragment(pointer);
        let wrapper = json!({ "$ref": format!("{SPEC_URI}#{fragment}") });
        jsonschema::draft202012::options()
            .should_validate_formats(true)
            .with_registry(registry)
            .build(&wrapper)
            .unwrap_or_else(|e| panic!("failed to compile Draft 2020-12 schema at {pointer}: {e}"))
    }

    fn validator(&self, pointer: &str) -> &Validator {
        self.validators
            .get(pointer)
            .unwrap_or_else(|| panic!("no compiled validator for pointer {pointer}"))
    }

    /// Resolves a `$ref` object (if present) into its JSON Pointer inside `openapi.yaml`.
    fn resolve_pointer<'a>(&'a self, ptr: &str) -> (String, &'a Value) {
        let value = self
            .doc
            .pointer(ptr)
            .unwrap_or_else(|| panic!("missing spec node at {ptr}"));
        if let Some(reference) = value["$ref"].as_str() {
            let target = reference
                .strip_prefix('#')
                .unwrap_or_else(|| panic!("external $ref not supported: {reference}"));
            let resolved = self
                .doc
                .pointer(target)
                .unwrap_or_else(|| panic!("unresolved $ref {reference}"));
            (target.to_owned(), resolved)
        } else {
            (ptr.to_owned(), value)
        }
    }

    /// Asserts that `req`'s HTTP method and path match `op_id`'s declaration in `openapi.yaml`.
    fn assert_request_matches_operation(&self, op_id: &str, req: &Req) {
        let op = self
            .operations
            .get(op_id)
            .unwrap_or_else(|| panic!("unknown operationId {op_id}"));
        assert_eq!(
            req.method.as_str(),
            op.method,
            "{op_id}: request method {} != spec method {}",
            req.method,
            op.method
        );
        let actual_path = req.uri.split('?').next().unwrap_or(&req.uri);
        assert!(
            path_matches_template(actual_path, &op.path),
            "{op_id}: request path {actual_path:?} does not match spec template {:?}",
            op.path
        );
    }

    /// Validates a JSON request body against an operation's declared `requestBody` schema.
    fn validate_request_body(&self, op_id: &str, media: &str, body: &Value) -> Result<(), String> {
        let op = self
            .operations
            .get(op_id)
            .ok_or_else(|| format!("unknown operationId {op_id}"))?;
        let ptr = format!(
            "{}/requestBody/content/{}/schema",
            op.pointer,
            escape_pointer(media)
        );
        validate_json(self.validator(&ptr), body, &format!("{op_id} request body"))
    }

    /// Validates an HTTP response against `openapi.yaml` for `op_id`.
    ///
    /// Checks:
    /// 1. The HTTP status is explicitly declared on the operation (or, for 4xx/5xx, maps to
    ///    `default` AND is one of the HTTP statuses documented by `Problem`).
    /// 2. Declared response headers are present where required and conform to their schemas.
    /// 3. For `204` / content-less responses, the body is empty.
    /// 4. For responses with `content`, `Content-Type` matches a declared media type and the
    ///    body (JSON `schema`, NDJSON `itemSchema`, or SSE `itemSchema` + `contentSchema`)
    ///    validates against Draft 2020-12 with format assertions.
    /// 5. For `Problem` responses, `status`, `code`, `type`, `title`, `Retry-After`, and
    ///    `WWW-Authenticate` all agree with the spec.
    fn validate_response(
        &self,
        op_id: &str,
        reply: &Reply,
        expect_schema_version: bool,
    ) -> Result<(), String> {
        let op = self
            .operations
            .get(op_id)
            .ok_or_else(|| format!("unknown operationId {op_id}"))?;
        let status_code = reply.status.as_u16();
        let status_key = status_code.to_string();
        let responses_ptr = format!("{}/responses", op.pointer);
        let responses = self
            .doc
            .pointer(&responses_ptr)
            .and_then(Value::as_object)
            .ok_or_else(|| format!("{op_id}: spec has no responses object"))?;

        let (resp_ptr, is_default_problem) = if responses.contains_key(&status_key) {
            (
                format!("{responses_ptr}/{}", escape_pointer(&status_key)),
                false,
            )
        } else if (400..=599).contains(&status_code) && responses.contains_key("default") {
            let allowed_error = PROBLEM_TABLE.iter().any(|(s, ..)| *s == status_code);
            if !allowed_error {
                return Err(format!(
                    "{op_id}: HTTP {status_code} is not declared on the operation or in Problem's documented statuses"
                ));
            }
            (format!("{responses_ptr}/default"), true)
        } else {
            return Err(format!(
                "{op_id}: HTTP {status_code} is not declared in openapi.yaml (declared: {:?})",
                responses.keys().collect::<Vec<_>>()
            ));
        };

        let (resolved_resp_ptr, resp_obj) = self.resolve_pointer(&resp_ptr);

        // 1. Validate response headers declared by the spec.
        self.validate_headers(
            op_id,
            status_code,
            &resolved_resp_ptr,
            resp_obj,
            &reply.headers,
            expect_schema_version,
        )?;

        // 2. Validate response body & Content-Type.
        let Some(content_obj) = resp_obj.get("content").and_then(Value::as_object) else {
            if !reply.bytes.is_empty() {
                return Err(format!(
                    "{op_id} HTTP {status_code}: spec declares no content, but body has {} bytes",
                    reply.bytes.len()
                ));
            }
            return Ok(());
        };

        let media_type = content_type_essence(&reply.headers).ok_or_else(|| {
            format!("{op_id} HTTP {status_code}: missing or invalid Content-Type header")
        })?;
        let Some(media_obj) = content_obj.get(media_type) else {
            return Err(format!(
                "{op_id} HTTP {status_code}: Content-Type {media_type:?} not declared in spec (declared: {:?})",
                content_obj.keys().collect::<Vec<_>>()
            ));
        };

        let media_ptr = format!("{resolved_resp_ptr}/content/{}", escape_pointer(media_type));
        if media_obj.get("schema").is_some() {
            let body_json: Value = serde_json::from_slice(&reply.bytes).map_err(|e| {
                format!(
                    "{op_id} HTTP {status_code}: body is not valid JSON ({e}): {}",
                    reply.text()
                )
            })?;
            let schema_ptr = format!("{media_ptr}/schema");
            validate_json(
                self.validator(&schema_ptr),
                &body_json,
                &format!("{op_id} HTTP {status_code} body"),
            )?;
            if is_default_problem || media_type == "application/problem+json" {
                validate_problem_invariants(op_id, status_code, &reply.headers, &body_json)?;
            }
        } else if media_obj.get("itemSchema").is_some() {
            let item_ptr = format!("{media_ptr}/itemSchema");
            match media_type {
                "application/x-ndjson" => {
                    self.validate_ndjson(op_id, &item_ptr, &reply.bytes)?;
                }
                "text/event-stream" => {
                    self.validate_sse(op_id, &item_ptr, &reply.bytes)?;
                }
                other => {
                    return Err(format!(
                        "{op_id}: unsupported streamed media type {other:?}"
                    ));
                }
            }
        } else {
            return Err(format!(
                "{op_id} HTTP {status_code}: media type {media_type:?} has neither schema nor itemSchema"
            ));
        }

        Ok(())
    }

    fn validate_headers(
        &self,
        op_id: &str,
        status_code: u16,
        resolved_resp_ptr: &str,
        resp_obj: &Value,
        actual: &HeaderMap,
        expect_schema_version: bool,
    ) -> Result<(), String> {
        let Some(declared_headers) = resp_obj.get("headers").and_then(Value::as_object) else {
            return Ok(());
        };
        for name in declared_headers.keys() {
            let hdr_ptr = format!("{resolved_resp_ptr}/headers/{}", escape_pointer(name));
            let (resolved_hdr_ptr, hdr_obj) = self.resolve_pointer(&hdr_ptr);

            // Mandatory version headers on every response (docs/cli-and-api.md, "Versions").
            let must_be_present = hdr_obj["required"].as_bool().unwrap_or(false)
                || name.eq_ignore_ascii_case("Muster-API-Version")
                || name.eq_ignore_ascii_case("Muster-Min-CLI-Version")
                || (expect_schema_version && name.eq_ignore_ascii_case("Muster-Schema-Version"));

            let values: Vec<_> = actual.get_all(name.as_str()).iter().collect();
            if values.is_empty() {
                if must_be_present {
                    return Err(format!(
                        "{op_id} HTTP {status_code}: missing required declared header {name}"
                    ));
                }
                continue;
            }
            if values.len() > 1 {
                return Err(format!(
                    "{op_id} HTTP {status_code}: header {name} appeared {} times",
                    values.len()
                ));
            }
            let raw = values[0].to_str().map_err(|_| {
                format!("{op_id} HTTP {status_code}: header {name} is not valid ASCII/UTF-8")
            })?;

            let schema_ptr = format!("{resolved_hdr_ptr}/schema");
            if let Some(schema_obj) = self.doc.pointer(&schema_ptr) {
                let coerced = coerce_header_value(raw, schema_obj).map_err(|e| {
                    format!("{op_id} HTTP {status_code}: header {name}={raw:?} {e}")
                })?;
                validate_json(
                    self.validator(&schema_ptr),
                    &coerced,
                    &format!("{op_id} HTTP {status_code} header {name}"),
                )?;
            }
        }
        Ok(())
    }

    fn validate_ndjson(&self, op_id: &str, item_ptr: &str, bytes: &[u8]) -> Result<(), String> {
        let text = std::str::from_utf8(bytes)
            .map_err(|e| format!("{op_id}: NDJSON body is not UTF-8: {e}"))?;
        if text.is_empty() {
            return Ok(());
        }
        let validator = self.validator(item_ptr);
        let trimmed = text.strip_suffix('\n').unwrap_or(text);
        for (idx, line) in trimmed.split('\n').enumerate() {
            let line = line.strip_suffix('\r').unwrap_or(line);
            if line.trim().is_empty() {
                return Err(format!("{op_id}: blank NDJSON line at line {}", idx + 1));
            }
            let item: Value = serde_json::from_str(line)
                .map_err(|e| format!("{op_id}: invalid JSON on NDJSON line {}: {e}", idx + 1))?;
            validate_json(
                validator,
                &item,
                &format!("{op_id} NDJSON line {}", idx + 1),
            )?;
        }
        Ok(())
    }

    fn validate_sse(&self, op_id: &str, item_ptr: &str, bytes: &[u8]) -> Result<(), String> {
        let text = std::str::from_utf8(bytes)
            .map_err(|e| format!("{op_id}: SSE stream is not UTF-8: {e}"))?;
        let item_validator = self.validator(item_ptr);
        let item_schema = self
            .doc
            .pointer(item_ptr)
            .ok_or_else(|| format!("{op_id}: missing SSE itemSchema at {item_ptr}"))?;

        let events = parse_sse_events(text);
        for (idx, event_obj) in events.iter().enumerate() {
            let event_val = Value::Object(event_obj.clone());
            validate_json(
                item_validator,
                &event_val,
                &format!("{op_id} SSE event {}", idx + 1),
            )?;

            // Draft 2020-12 treats `contentMediaType` + `contentSchema` as annotations,
            // so validate embedded JSON content explicitly.
            if let Some(props) = item_schema.get("properties").and_then(Value::as_object) {
                for (prop_name, prop_schema) in props {
                    if prop_schema.get("contentMediaType").and_then(Value::as_str)
                        == Some("application/json")
                        && prop_schema.get("contentSchema").is_some()
                        && let Some(raw_str) = event_obj.get(prop_name).and_then(Value::as_str)
                    {
                        let inner: Value = serde_json::from_str(raw_str).map_err(|e| {
                            format!(
                                "{op_id} SSE event {}: field {prop_name:?} is not valid JSON ({e}): {raw_str:?}",
                                idx + 1
                            )
                        })?;
                        let content_ptr = format!(
                            "{item_ptr}/properties/{}/contentSchema",
                            escape_pointer(prop_name)
                        );
                        validate_json(
                            self.validator(&content_ptr),
                            &inner,
                            &format!("{op_id} SSE event {} {prop_name} contentSchema", idx + 1),
                        )?;
                    }
                }
            }
        }
        Ok(())
    }
}

fn validate_problem_invariants(
    op_id: &str,
    http_status: u16,
    headers: &HeaderMap,
    body: &Value,
) -> Result<(), String> {
    let body_status = body["status"]
        .as_u64()
        .ok_or_else(|| format!("{op_id} HTTP {http_status}: Problem.status must be an integer"))?;
    if body_status != u64::from(http_status) {
        return Err(format!(
            "{op_id} HTTP {http_status}: Problem.status ({body_status}) disagrees with HTTP status ({http_status})"
        ));
    }
    let code = body["code"]
        .as_u64()
        .ok_or_else(|| format!("{op_id} HTTP {http_status}: Problem.code must be an integer"))?;
    // Exit code 1 has three problem types, told apart by their statuses.
    let Some(&(_, _, want_slug, want_title)) = PROBLEM_TABLE
        .iter()
        .find(|(s, c, ..)| *s == http_status && *c == code)
    else {
        return Err(format!(
            "{op_id}: no documented problem has Problem.code {code} and HTTP {http_status}"
        ));
    };
    let want_type = format!("https://muster.local/errors/{want_slug}");
    if body["type"].as_str() != Some(want_type.as_str()) {
        return Err(format!(
            "{op_id} HTTP {http_status}: Problem.type {:?} != expected {want_type:?}",
            body["type"]
        ));
    }
    if body["title"].as_str() != Some(want_title) {
        return Err(format!(
            "{op_id} HTTP {http_status}: Problem.title {:?} != expected {want_title:?}",
            body["title"]
        ));
    }

    // Spec-declared conditional headers on Problem responses.
    let has_retry_after = headers.contains_key(header::RETRY_AFTER);
    if code == 5 && !has_retry_after {
        return Err(format!(
            "{op_id} HTTP {http_status}: Busy (code 5) must include Retry-After header"
        ));
    }
    if code != 5 && has_retry_after {
        return Err(format!(
            "{op_id} HTTP {http_status}: non-Busy (code {code}) must not include Retry-After header"
        ));
    }

    let www_auth = headers
        .get(header::WWW_AUTHENTICATE)
        .and_then(|v| v.to_str().ok());
    if code == 8 && www_auth != Some("Bearer") {
        return Err(format!(
            "{op_id} HTTP {http_status}: Unauthorized (code 8) must include WWW-Authenticate: Bearer, got {www_auth:?}"
        ));
    }
    if code != 8 && www_auth.is_some() {
        return Err(format!(
            "{op_id} HTTP {http_status}: non-Unauthorized (code {code}) must not include WWW-Authenticate"
        ));
    }

    Ok(())
}

fn coerce_header_value(raw: &str, schema: &Value) -> Result<Value, String> {
    match schema["type"].as_str() {
        Some("integer") => raw
            .parse::<i64>()
            .map(Value::from)
            .map_err(|_| "is not a base-10 integer".to_owned()),
        Some("boolean") => match raw {
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            _ => Err("is not a boolean".to_owned()),
        },
        _ => Ok(Value::String(raw.to_owned())),
    }
}

fn validate_json(validator: &Validator, instance: &Value, context: &str) -> Result<(), String> {
    let errors: Vec<String> = validator
        .iter_errors(instance)
        .map(|err| format!("  - {} (at {})", err, err.instance_path()))
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{context}: schema validation failed:\n{}\ninstance: {instance}",
            errors.join("\n")
        ))
    }
}

fn escape_pointer(segment: &str) -> String {
    segment.replace('~', "~0").replace('/', "~1")
}

/// Percent-encodes characters that are not allowed unescaped in a URI fragment (RFC 3986),
/// such as `{` and `}` in OpenAPI path templates like `/v1/tasks/{id}`.
fn encode_uri_fragment(pointer: &str) -> String {
    let mut out = String::with_capacity(pointer.len());
    for byte in pointer.bytes() {
        let allowed = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'.'
                    | b'_'
                    | b'~'
                    | b'/'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
                    | b':'
                    | b'@'
                    | b'?'
            );
        if allowed {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn path_matches_template(actual: &str, template: &str) -> bool {
    let actual_segs: Vec<&str> = actual.split('/').collect();
    let tmpl_segs: Vec<&str> = template.split('/').collect();
    if actual_segs.len() != tmpl_segs.len() {
        return false;
    }
    actual_segs.iter().zip(tmpl_segs.iter()).all(|(a, t)| {
        if t.starts_with('{') && t.ends_with('}') {
            !a.is_empty()
        } else {
            a == t
        }
    })
}

fn content_type_essence(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    Some(raw.split(';').next()?.trim())
}

/// Parses a `text/event-stream` payload into SSE event objects (`id`, `data`, `event`).
fn parse_sse_events(text: &str) -> Vec<Map<String, Value>> {
    let normalized = text.replace("\r\n", "\n");
    let mut events = Vec::new();
    let mut id: Option<String> = None;
    let mut event_name: Option<String> = None;
    let mut data_lines: Vec<String> = Vec::new();

    let flush = |id: &mut Option<String>,
                 event_name: &mut Option<String>,
                 data_lines: &mut Vec<String>,
                 out: &mut Vec<Map<String, Value>>| {
        if id.is_none() && event_name.is_none() && data_lines.is_empty() {
            return;
        }
        let mut obj = Map::new();
        if let Some(id_val) = id.take() {
            obj.insert("id".to_owned(), Value::String(id_val));
        }
        if let Some(name) = event_name.take() {
            obj.insert("event".to_owned(), Value::String(name));
        }
        if !data_lines.is_empty() {
            obj.insert("data".to_owned(), Value::String(data_lines.join("\n")));
            data_lines.clear();
        }
        out.push(obj);
    };

    for line in normalized.lines() {
        if line.is_empty() {
            flush(&mut id, &mut event_name, &mut data_lines, &mut events);
            continue;
        }
        if line.starts_with(':') {
            continue;
        }
        let (field, rest) = match line.split_once(':') {
            Some((f, r)) => (f, r.strip_prefix(' ').unwrap_or(r)),
            None => (line, ""),
        };
        match field {
            "id" => id = Some(rest.to_owned()),
            "event" => event_name = Some(rest.to_owned()),
            "data" => data_lines.push(rest.to_owned()),
            _ => {}
        }
    }
    flush(&mut id, &mut event_name, &mut data_lines, &mut events);
    events
}

// ---- Running musterd Test Rig (Real TCP + HTTP/1.1) ---------------------------------

const OWNER: UserId = UserId(1001);
const MAC_TOKEN: &str = "contract-mac-token-0123456789abcdef";
const DEBIAN_TOKEN: &str = "contract-debian-token-fedcba9876543210";

fn t0() -> Timestamp {
    "2026-11-24T00:00:00Z".parse().unwrap()
}

fn test_config(bind: SocketAddr) -> Config {
    Config::parse(
        &format!(
            r#"
bind = "{bind}"
allowed_peers = ["host-b", "host-a"]
machine_tokens = "/nonexistent/machine-tokens.toml"
database_url = "ws://127.0.0.1:8000"
database_user = "musterd"
"#
        ),
        Path::new("musterd.toml"),
        None,
    )
    .unwrap()
}

/// A real running `musterd` server bound to an ephemeral loopback port over `MemStore`.
struct LiveServer {
    addr: SocketAddr,
    store: Arc<MemStore>,
    clock: MemClock,
    state: AppState<MemStore>,
    keys: AtomicU64,
    expect_schema_version: bool,
    shutdown: Option<oneshot::Sender<()>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for LiveServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        self.handle.abort();
    }
}

impl LiveServer {
    /// Starts `musterd::serve` on `127.0.0.1:0`, initializing `vitals.schema_version` just
    /// as `prepare_to_serve` does at real server startup.
    async fn start() -> Self {
        Self::start_with(
            FixedPeers::new().with(IpAddr::V4(Ipv4Addr::LOCALHOST), "host-a", Some(OWNER)),
            true,
        )
        .await
    }

    async fn start_with(peers: FixedPeers, prime_schema_version: bool) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().unwrap();
        let clock = MemClock::new(t0());
        let store = Arc::new(MemStore::new(clock.clone()));
        let config = test_config(addr);
        let auth = Arc::new(Auth::for_config(
            peers,
            &config,
            Arc::new(MachineTokens::new([
                ("mac".parse().unwrap(), TokenHash::of(MAC_TOKEN)),
                ("debian".parse().unwrap(), TokenHash::of(DEBIAN_TOKEN)),
            ])),
        ));
        let shared_clock = clock.clone();
        let state = AppState::new(Arc::clone(&store), config)
            .with_clock(Arc::new(move || shared_clock.now()));
        if prime_schema_version {
            let db = store.status().await.unwrap();
            state.vitals().set_schema_version(db.schema_version);
        }
        let (tx, rx) = oneshot::channel::<()>();
        let server_state = state.clone();
        let handle = tokio::spawn(async move {
            let _ = serve(listener, server_state, auth, async move {
                let _ = rx.await;
            })
            .await;
        });
        Self {
            addr,
            store,
            clock,
            state,
            keys: AtomicU64::new(0),
            expect_schema_version: prime_schema_version,
            shutdown: Some(tx),
            handle,
        }
    }

    fn advance(&self, by: SignedDuration) {
        self.clock.advance(by).unwrap();
    }

    fn fresh_key(&self) -> String {
        format!("\"contract-{}\"", self.keys.fetch_add(1, Ordering::SeqCst))
    }

    /// Sends a real HTTP/1.1 request to the running `musterd` over TCP.
    async fn send(&self, req: Req) -> Reply {
        self.advance(SignedDuration::from_millis(10));
        let stream = TcpStream::connect(self.addr)
            .await
            .expect("connect to live musterd");
        let io = TokioIo::new(stream);
        let (mut sender, conn) = http1::handshake(io)
            .await
            .expect("HTTP/1.1 client handshake");
        let conn_task = tokio::spawn(async move {
            let _ = conn.await;
        });

        let mut builder = Request::builder()
            .method(req.method)
            .uri(&req.uri)
            .header(header::HOST, self.addr.to_string());
        if let Some(token) = &req.token {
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
        let body = match req.body {
            Some(bytes) => Body::from(bytes),
            None => Body::empty(),
        };
        let http_req = builder.body(body).unwrap();
        let response = sender
            .send_request(http_req)
            .await
            .expect("HTTP request failed");
        let (parts, body) = response.into_parts();
        let bytes = body
            .collect()
            .await
            .expect("read response body")
            .to_bytes()
            .to_vec();
        conn_task.abort();
        Reply {
            status: parts.status,
            headers: parts.headers,
            bytes,
        }
    }

    /// Sends a request for a stream that never ends, reads what it sends for two seconds,
    /// up to the last whole event, asserts 200, and validates that against `openapi.yaml`.
    /// If it `sends` an event, the two seconds begin with it, however late a loaded machine
    /// makes it.
    async fn check_stream(
        &self,
        op_id: &str,
        req: Req,
        sends: bool,
        recorder: &mut CoverageRecorder,
    ) -> Reply {
        CONTRACT.assert_request_matches_operation(op_id, &req);
        self.advance(SignedDuration::from_millis(10));
        let stream = TcpStream::connect(self.addr)
            .await
            .expect("connect to live musterd");
        let (mut sender, conn) = http1::handshake(TokioIo::new(stream))
            .await
            .expect("HTTP/1.1 client handshake");
        let conn_task = tokio::spawn(async move {
            let _ = conn.await;
        });
        let mut builder = Request::builder()
            .method(req.method)
            .uri(&req.uri)
            .header(header::HOST, self.addr.to_string());
        if let Some(token) = &req.token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        if let Some(agent) = &req.agent {
            builder = builder.header("muster-agent", agent);
        }
        for (name, value) in &req.headers {
            builder = builder.header(*name, value);
        }
        let response = sender
            .send_request(builder.body(Body::empty()).unwrap())
            .await
            .expect("HTTP request failed");
        let (parts, mut body) = response.into_parts();
        let mut bytes = Vec::new();
        let from_now = |secs| tokio::time::Instant::now() + Duration::from_secs(secs);
        let mut waits = sends;
        let mut deadline = from_now(if sends { 60 } else { 2 });
        while let Ok(Some(Ok(frame))) = tokio::time::timeout_at(deadline, body.frame()).await {
            if let Ok(data) = frame.into_data() {
                bytes.extend_from_slice(&data);
            }
            if waits && String::from_utf8_lossy(&bytes).contains("\ndata: ") {
                waits = false;
                deadline = from_now(2);
            }
        }
        conn_task.abort();
        let end = bytes
            .windows(2)
            .rposition(|w| w == b"\n\n")
            .map_or(0, |at| at + 2);
        bytes.truncate(end);
        let reply = Reply {
            status: parts.status,
            headers: parts.headers,
            bytes,
        };
        CONTRACT
            .validate_response(op_id, &reply, self.expect_schema_version)
            .unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(reply.status, StatusCode::OK, "{op_id}");
        recorder.record(op_id, reply.status.as_u16());
        reply
    }

    /// Sends a request, asserts the expected HTTP status, and validates the response against
    /// `openapi.yaml` for `op_id`.
    async fn check(
        &self,
        op_id: &str,
        req: Req,
        expected_status: StatusCode,
        recorder: Option<&mut CoverageRecorder>,
    ) -> Reply {
        CONTRACT.assert_request_matches_operation(op_id, &req);
        let reply = self.send(req).await;
        CONTRACT
            .validate_response(op_id, &reply, self.expect_schema_version)
            .unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(
            reply.status,
            expected_status,
            "{op_id}: expected HTTP {}, got HTTP {}: {}",
            expected_status.as_u16(),
            reply.status.as_u16(),
            reply.text()
        );
        if let Some(rec) = recorder {
            rec.record(op_id, reply.status.as_u16());
        }
        reply
    }
}

/// Request builder for `LiveServer`.
#[derive(Debug, Clone)]
struct Req {
    method: Method,
    uri: String,
    token: Option<String>,
    agent: Option<String>,
    keys: Vec<String>,
    headers: Vec<(&'static str, String)>,
    body: Option<Vec<u8>>,
}

impl Req {
    fn new(method: Method, uri: impl Into<String>) -> Self {
        Self {
            method,
            uri: uri.into(),
            token: Some(MAC_TOKEN.to_owned()),
            agent: Some("mac:contract".to_owned()),
            keys: Vec::new(),
            headers: Vec::new(),
            body: None,
        }
    }

    fn get(uri: impl Into<String>) -> Self {
        Self::new(Method::GET, uri)
    }

    fn post(uri: impl Into<String>) -> Self {
        Self::new(Method::POST, uri)
    }

    fn patch(uri: impl Into<String>) -> Self {
        Self::new(Method::PATCH, uri)
    }

    fn delete(uri: impl Into<String>) -> Self {
        Self::new(Method::DELETE, uri)
    }

    fn json(mut self, body: &Value) -> Self {
        self.headers
            .push(("content-type", "application/json".to_owned()));
        self.body = Some(serde_json::to_vec(body).unwrap());
        self
    }

    fn raw(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = Some(body.into());
        self
    }

    fn key(mut self, key: impl Into<String>) -> Self {
        self.keys.push(key.into());
        self
    }

    fn agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = Some(agent.into());
        self
    }

    fn no_agent(mut self) -> Self {
        self.agent = None;
        self
    }

    fn no_token(mut self) -> Self {
        self.token = None;
        self
    }

    fn token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    fn debian(mut self, agent: impl Into<String>) -> Self {
        self.token = Some(DEBIAN_TOKEN.to_owned());
        self.agent = Some(agent.into());
        self
    }

    fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }
}

/// A captured HTTP response.
#[derive(Debug, Clone)]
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
            .unwrap_or_else(|e| panic!("response body is not JSON ({e}): {}", self.text()))
    }
}

/// Tracks every `(operationId, http_status)` pair actually exercised and validated against
/// the running server.
#[derive(Debug, Default)]
struct CoverageRecorder {
    seen: BTreeMap<String, BTreeSet<u16>>,
}

impl CoverageRecorder {
    fn record(&mut self, op_id: &str, status: u16) {
        self.seen
            .entry(op_id.to_owned())
            .or_default()
            .insert(status);
    }
}

// ---- Completeness & Full-Contract Exercise ------------------------------------------

/// Exercises every single operation in `openapi.yaml` against a running `musterd`,
/// validates every response (status, headers, media type, body) against the spec, and
/// fails if any operation in `openapi.yaml` has no contract case.
#[tokio::test]
async fn every_spec_operation_is_covered_and_validated() {
    let srv = LiveServer::start().await;
    let mut rec = CoverageRecorder::default();

    exercise_status_and_projects(&srv, &mut rec).await;
    for (req, status) in [
        (Req::get("/v1/doctor"), StatusCode::OK),
        (Req::get("/v1/doctor").no_token(), StatusCode::UNAUTHORIZED),
        (
            Req::get("/v1/doctor?unknown=1"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        srv.check("doctor", req, status, Some(&mut rec)).await;
    }
    exercise_map_repo(&srv, &mut rec).await;
    let (main_id, target_id, extra_id) = exercise_create_tasks(&srv, &mut rec).await;
    exercise_links(&srv, &mut rec, &main_id, &target_id, &extra_id).await;
    exercise_notes_and_reads(&srv, &mut rec, &main_id).await;
    exercise_edit_and_defer(&srv, &mut rec, &main_id, &extra_id).await;
    let token1 = exercise_claim_and_edit_conflicts(&srv, &mut rec, &main_id, &target_id).await;
    let token_takeover = exercise_renew_and_takeover(&srv, &mut rec, &main_id, &token1).await;
    exercise_release(&srv, &mut rec, &main_id, &token_takeover).await;
    let (next_id, next_token) = exercise_claim_next(&srv, &mut rec).await;
    exercise_block_and_unblock(&srv, &mut rec, &next_id, &next_token).await;
    exercise_close(&srv, &mut rec, &next_id, &extra_id).await;
    exercise_duplicate_and_reopen(&srv, &mut rec, &main_id, &next_id).await;
    exercise_show(&srv, &mut rec, &main_id).await;
    exercise_subscriptions(&srv, &mut rec).await;
    exercise_unimplemented_error_paths(&srv, &mut rec, &main_id).await;
    exercise_notices(&srv, &mut rec).await;
    exercise_agents(&srv, &mut rec).await;
    exercise_machines(&srv, &mut rec).await;
    assert_spec_completeness(&rec);
}

async fn exercise_status_and_projects(srv: &LiveServer, rec: &mut CoverageRecorder) {
    // 1. serverStatus: GET /v1/status (200, 422, 401)
    srv.check(
        "serverStatus",
        Req::get("/v1/status"),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    srv.check(
        "serverStatus",
        Req::get("/v1/status?unknown=1"),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;
    srv.check(
        "serverStatus",
        Req::get("/v1/status").no_token(),
        StatusCode::UNAUTHORIZED,
        Some(rec),
    )
    .await;

    // 2. listProjects (empty): GET /v1/projects (200, 401)
    srv.check(
        "listProjects",
        Req::get("/v1/projects"),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    srv.check(
        "listProjects",
        Req::get("/v1/projects").no_token(),
        StatusCode::UNAUTHORIZED,
        Some(rec),
    )
    .await;

    // 3. addProject: POST /v1/projects (201, replay 201, 422 duplicate/invalid, 401)
    let create_proj_body = json!({"key": "uwb", "name": "UWB Positioning"});
    CONTRACT
        .validate_request_body("addProject", "application/json", &create_proj_body)
        .unwrap();
    let proj_key = srv.fresh_key();
    let proj_created = srv
        .check(
            "addProject",
            Req::post("/v1/projects")
                .key(&proj_key)
                .json(&create_proj_body),
            StatusCode::CREATED,
            Some(rec),
        )
        .await;
    let proj_replayed = srv
        .check(
            "addProject",
            Req::post("/v1/projects")
                .key(&proj_key)
                .json(&create_proj_body),
            StatusCode::CREATED,
            Some(rec),
        )
        .await;
    assert_eq!(proj_created.bytes, proj_replayed.bytes);
    // Duplicate project key -> 422 (exit 1).
    srv.check(
        "addProject",
        Req::post("/v1/projects")
            .key(srv.fresh_key())
            .json(&json!({"key": "uwb", "name": "Duplicate"})),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;
    // Second project for cross-project repo collision checks.
    srv.check(
        "addProject",
        Req::post("/v1/projects")
            .key(srv.fresh_key())
            .json(&json!({"key": "other", "name": "Other Project"})),
        StatusCode::CREATED,
        Some(rec),
    )
    .await;
}

async fn exercise_map_repo(srv: &LiveServer, rec: &mut CoverageRecorder) {
    // 4. mapRepo: POST /v1/projects/{key}/repos (200 remote & path, 404, 422, 401)
    let remote_body = json!({"repo": {"by": "remote", "url": "git@github.com:aacruzgon/uwb.git"}});
    let path_body = json!({"repo": {"by": "path", "machine": "mac", "path": "/Users/a/uwb"}});
    CONTRACT
        .validate_request_body("mapRepo", "application/json", &remote_body)
        .unwrap();
    CONTRACT
        .validate_request_body("mapRepo", "application/json", &path_body)
        .unwrap();
    srv.check(
        "mapRepo",
        Req::post("/v1/projects/uwb/repos")
            .key(srv.fresh_key())
            .json(&remote_body),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    srv.check(
        "mapRepo",
        Req::post("/v1/projects/uwb/repos")
            .key(srv.fresh_key())
            .json(&path_body),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    // Project not found -> 404.
    srv.check(
        "mapRepo",
        Req::post("/v1/projects/nope/repos")
            .key(srv.fresh_key())
            .json(&remote_body),
        StatusCode::NOT_FOUND,
        Some(rec),
    )
    .await;
    // Remote already mapped to another project -> 422.
    srv.check(
        "mapRepo",
        Req::post("/v1/projects/other/repos")
            .key(srv.fresh_key())
            .json(&json!({"repo": {"by": "remote", "url": "https://github.com/aacruzgon/uwb"}})),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;
    // Populated listProjects now carries both RepoView variants.
    srv.check(
        "listProjects",
        Req::get("/v1/projects"),
        StatusCode::OK,
        Some(rec),
    )
    .await;
}

async fn exercise_create_tasks(
    srv: &LiveServer,
    rec: &mut CoverageRecorder,
) -> (String, String, String) {
    // 5. createTask: POST /v1/tasks (201 minimal & full, 404 missing project, 422 invalid)
    let epic_body = json!({"project": "uwb", "title": "Main Epic", "kind": "epic"});
    let epic = srv
        .check(
            "createTask",
            Req::post("/v1/tasks").key(srv.fresh_key()).json(&epic_body),
            StatusCode::CREATED,
            Some(rec),
        )
        .await
        .json();
    let epic_id = epic["id"].as_str().unwrap().to_owned();

    let target_task = srv
        .check(
            "createTask",
            Req::post("/v1/tasks")
                .key(srv.fresh_key())
                .json(&json!({"project": "uwb", "title": "Relay restart target", "body": "after the outage"})),
            StatusCode::CREATED,
            Some(rec),
        )
        .await
        .json();
    let target_id = target_task["id"].as_str().unwrap().to_owned();

    let full_task_body = json!({
        "project": "uwb",
        "title": "Fix relay timeout",
        "body": "Investigate packet drops on channel 9.",
        "kind": "bug",
        "priority": 1,
        "labels": ["rf", "urgent"],
        "acceptance": ["passes bench test"],
        "files": ["src/relay.rs"],
        "blocks": [target_id],
        "parent": epic_id
    });
    CONTRACT
        .validate_request_body("createTask", "application/json", &full_task_body)
        .unwrap();
    let t_main = srv
        .check(
            "createTask",
            Req::post("/v1/tasks")
                .key(srv.fresh_key())
                .json(&full_task_body),
            StatusCode::CREATED,
            Some(rec),
        )
        .await
        .json();
    let main_id = t_main["id"].as_str().unwrap().to_owned();

    let t_extra = srv
        .check(
            "createTask",
            Req::post("/v1/tasks")
                .key(srv.fresh_key())
                .json(&json!({"project": "uwb", "title": "Secondary task", "priority": 2, "labels": ["rf"]})),
            StatusCode::CREATED,
            Some(rec),
        )
        .await
        .json();
    let extra_id = t_extra["id"].as_str().unwrap().to_owned();

    srv.check(
        "createTask",
        Req::post("/v1/tasks")
            .key(srv.fresh_key())
            .json(&json!({"project": "nope", "title": "Missing project"})),
        StatusCode::NOT_FOUND,
        Some(rec),
    )
    .await;
    srv.check(
        "createTask",
        Req::post("/v1/tasks")
            .key(srv.fresh_key())
            .json(&json!({"project": "uwb", "title": "", "priority": 9})),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;

    (main_id, target_id, extra_id)
}

async fn exercise_links(
    srv: &LiveServer,
    rec: &mut CoverageRecorder,
    main_id: &str,
    target_id: &str,
    extra_id: &str,
) {
    // 6. linkTask & 7. unlinkTask: POST /v1/tasks/{id}/links (201, 404, 422) & DELETE (204, 404, 422)
    let link_body = json!({"kind": "relates_to", "to": extra_id});
    CONTRACT
        .validate_request_body("linkTask", "application/json", &link_body)
        .unwrap();
    srv.check(
        "linkTask",
        Req::post(format!("/v1/tasks/{main_id}/links"))
            .key(srv.fresh_key())
            .json(&link_body),
        StatusCode::CREATED,
        Some(rec),
    )
    .await;
    // Duplicate edge / cycle / self-link -> 422.
    srv.check(
        "linkTask",
        Req::post(format!("/v1/tasks/{main_id}/links"))
            .key(srv.fresh_key())
            .json(&link_body),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;
    srv.check(
        "linkTask",
        Req::post(format!("/v1/tasks/{target_id}/links"))
            .key(srv.fresh_key())
            .json(&json!({"kind": "blocks", "to": main_id})),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;
    srv.check(
        "linkTask",
        Req::post("/v1/tasks/uwb-999/links")
            .key(srv.fresh_key())
            .json(&link_body),
        StatusCode::NOT_FOUND,
        Some(rec),
    )
    .await;

    srv.check(
        "unlinkTask",
        Req::delete(format!("/v1/tasks/{main_id}/links/relates_to/{extra_id}"))
            .key(srv.fresh_key()),
        StatusCode::NO_CONTENT,
        Some(rec),
    )
    .await;
    srv.check(
        "unlinkTask",
        Req::delete(format!("/v1/tasks/{main_id}/links/relates_to/{extra_id}"))
            .key(srv.fresh_key()),
        StatusCode::NOT_FOUND,
        Some(rec),
    )
    .await;
    srv.check(
        "unlinkTask",
        Req::delete(format!("/v1/tasks/{main_id}/links/notakind/{extra_id}")).key(srv.fresh_key()),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;
}

async fn exercise_notes_and_reads(srv: &LiveServer, rec: &mut CoverageRecorder, main_id: &str) {
    // 8. addNote: POST /v1/tasks/{id}/notes (201, 404, 422)
    for kind in ["progress", "finding", "question", "report"] {
        let note_body = json!({"kind": kind, "body": format!("note-{kind} mentions outage")});
        CONTRACT
            .validate_request_body("addNote", "application/json", &note_body)
            .unwrap();
        srv.check(
            "addNote",
            Req::post(format!("/v1/tasks/{main_id}/notes"))
                .key(srv.fresh_key())
                .json(&note_body),
            StatusCode::CREATED,
            Some(rec),
        )
        .await;
    }
    let sourced = json!({"kind": "comment", "body": "keep it", "source": "a comment"});
    CONTRACT
        .validate_request_body("addNote", "application/json", &sourced)
        .unwrap();
    // The second time, the answer is the first's note.
    for _ in 0..2 {
        srv.check(
            "addNote",
            Req::post(format!("/v1/tasks/{main_id}/notes"))
                .key(srv.fresh_key())
                .json(&sourced),
            StatusCode::CREATED,
            Some(rec),
        )
        .await;
    }
    srv.check(
        "addNote",
        Req::post("/v1/tasks/uwb-999/notes")
            .key(srv.fresh_key())
            .json(&json!({"kind": "progress", "body": "missing"})),
        StatusCode::NOT_FOUND,
        Some(rec),
    )
    .await;
    srv.check(
        "addNote",
        Req::post(format!("/v1/tasks/{main_id}/notes"))
            .key(srv.fresh_key())
            .json(&json!({"kind": "invalid", "body": "x"})),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;

    // 9. readyTasks: GET /v1/ready (200 plain & filtered, 422)
    srv.check(
        "readyTasks",
        Req::get("/v1/ready"),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    srv.check(
        "readyTasks",
        Req::get("/v1/ready?project=uwb&label=rf&limit=5"),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    srv.check(
        "readyTasks",
        Req::get("/v1/ready?limit=0"),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;

    // 10. searchTasks: GET /v1/search (200 matches & empty, 422)
    srv.check(
        "searchTasks",
        Req::get("/v1/search?q=relay%20outage&project=uwb&limit=10"),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    srv.check(
        "searchTasks",
        Req::get("/v1/search?q=zzzznotfound"),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    srv.check(
        "searchTasks",
        Req::get("/v1/search"),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;
    srv.check(
        "searchTasks",
        Req::get("/v1/search?q=%3F%21"),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;
}

async fn exercise_edit_and_defer(
    srv: &LiveServer,
    rec: &mut CoverageRecorder,
    main_id: &str,
    extra_id: &str,
) {
    // 11. editTask: PATCH /v1/tasks/{id} (200, 404, 422; 409 checked while claimed below)
    let edit_body = json!({"title": "Fix relay timeout v2", "add_labels": ["triaged"]});
    CONTRACT
        .validate_request_body("editTask", "application/json", &edit_body)
        .unwrap();
    srv.check(
        "editTask",
        Req::patch(format!("/v1/tasks/{main_id}"))
            .key(srv.fresh_key())
            .json(&edit_body),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    srv.check(
        "editTask",
        Req::patch("/v1/tasks/uwb-999")
            .key(srv.fresh_key())
            .json(&edit_body),
        StatusCode::NOT_FOUND,
        Some(rec),
    )
    .await;
    srv.check(
        "editTask",
        Req::patch(format!("/v1/tasks/{main_id}"))
            .key(srv.fresh_key())
            .json(&json!({"unknown_field": 1})),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;

    // 12. deferTask: POST /v1/tasks/{id}/defer (200 set & clear, 404, 422)
    let defer_body = json!({"until": "2027-01-01T00:00:00Z"});
    CONTRACT
        .validate_request_body("deferTask", "application/json", &defer_body)
        .unwrap();
    srv.check(
        "deferTask",
        Req::post(format!("/v1/tasks/{extra_id}/defer"))
            .key(srv.fresh_key())
            .json(&defer_body),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    // List tasks while extra_id is deferred (covers `defer_until` in TaskView).
    srv.check(
        "listTasks",
        Req::get("/v1/tasks"),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    // Clear deferral with empty body (`requestBody.required: false`).
    srv.check(
        "deferTask",
        Req::post(format!("/v1/tasks/{extra_id}/defer")).key(srv.fresh_key()),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    srv.check(
        "deferTask",
        Req::post("/v1/tasks/uwb-999/defer")
            .key(srv.fresh_key())
            .json(&json!({"until": null})),
        StatusCode::NOT_FOUND,
        Some(rec),
    )
    .await;
    srv.check(
        "deferTask",
        Req::post(format!("/v1/tasks/{extra_id}/defer"))
            .key(srv.fresh_key())
            .json(&json!({"until": "not-a-timestamp"})),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;
}

async fn exercise_claim_and_edit_conflicts(
    srv: &LiveServer,
    rec: &mut CoverageRecorder,
    main_id: &str,
    target_id: &str,
) -> String {
    // 13. claimTask: POST /v1/tasks/{id}/claim (200 empty body, repeat, take_over_expired, 409, 404, 422)
    let claim1 = srv
        .check(
            "claimTask",
            Req::post(format!("/v1/tasks/{main_id}/claim"))
                .agent("mac:worker-1")
                .key(srv.fresh_key()),
            StatusCode::OK,
            Some(rec),
        )
        .await
        .json();
    let token1 = claim1["token"].as_str().unwrap().to_owned();
    assert_eq!(claim1["mode"], "fresh");
    assert_eq!(claim1["repeat"], "new");

    // Same agent claiming again -> `repeat: already_yours`.
    let claim1_again = srv
        .check(
            "claimTask",
            Req::post(format!("/v1/tasks/{main_id}/claim"))
                .agent("mac:worker-1")
                .key(srv.fresh_key())
                .json(&json!({"lease": "10m"})),
            StatusCode::OK,
            Some(rec),
        )
        .await
        .json();
    assert_eq!(claim1_again["repeat"], "already_yours");

    // Rival agent claiming held task -> 409 (code 3: AlreadyClaimed).
    let conflict = srv
        .check(
            "claimTask",
            Req::post(format!("/v1/tasks/{main_id}/claim"))
                .agent("mac:rival")
                .key(srv.fresh_key()),
            StatusCode::CONFLICT,
            Some(rec),
        )
        .await
        .json();
    assert_eq!(conflict["code"], 3);

    // Rival agent editing held task without force -> 409 (code 3), and with force -> 200.
    srv.check(
        "editTask",
        Req::patch(format!("/v1/tasks/{main_id}"))
            .agent("mac:rival")
            .key(srv.fresh_key())
            .json(&json!({"title": "Unauthorized edit"})),
        StatusCode::CONFLICT,
        Some(rec),
    )
    .await;
    srv.check(
        "editTask",
        Req::patch(format!("/v1/tasks/{main_id}"))
            .agent("mac:rival")
            .key(srv.fresh_key())
            .json(&json!({"title": "Force edit", "force": true})),
        StatusCode::OK,
        Some(rec),
    )
    .await;

    // Blocked task cannot be claimed -> 422; missing task -> 404.
    srv.check(
        "claimTask",
        Req::post(format!("/v1/tasks/{target_id}/claim")).key(srv.fresh_key()),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;
    srv.check(
        "claimTask",
        Req::post("/v1/tasks/uwb-999/claim").key(srv.fresh_key()),
        StatusCode::NOT_FOUND,
        Some(rec),
    )
    .await;

    token1
}

async fn exercise_renew_and_takeover(
    srv: &LiveServer,
    rec: &mut CoverageRecorder,
    main_id: &str,
    token1: &str,
) -> String {
    // 14. renewTask: POST /v1/tasks/{id}/renew (200 extended, 200 revived after reaper, 409, 404, 422)
    let renew_body = json!({"token": token1, "lease": "2m"});
    CONTRACT
        .validate_request_body("renewTask", "application/json", &renew_body)
        .unwrap();
    let extended = srv
        .check(
            "renewTask",
            Req::post(format!("/v1/tasks/{main_id}/renew"))
                .agent("mac:worker-1")
                .key(srv.fresh_key())
                .json(&renew_body),
            StatusCode::OK,
            Some(rec),
        )
        .await
        .json();
    assert_eq!(extended["mode"], "extended");

    // Advance past lease and run the reaper so `last_claim.ended == "expired"` and a
    // `{"system": "reaper"}` event exist in history, then revive the claim. The 2-minute
    // renewal kept the claim's longer lease, since a renewal never shortens one.
    let until: Timestamp = extended["lease_until"].as_str().unwrap().parse().unwrap();
    assert!(until > srv.clock.now() + SignedDuration::from_mins(2));
    srv.advance(until.duration_since(srv.clock.now()) + SignedDuration::from_secs(1));
    let expired = srv.store.expire_leases(srv.clock.now()).await.unwrap();
    assert_eq!(expired.len(), 1);
    let revived = srv
        .check(
            "renewTask",
            Req::post(format!("/v1/tasks/{main_id}/renew"))
                .agent("mac:worker-1")
                .key(srv.fresh_key())
                .json(&json!({"token": token1, "lease": "2m"})),
            StatusCode::OK,
            Some(rec),
        )
        .await
        .json();
    assert_eq!(revived["mode"], "revived");

    // Let the revived lease expire without reaping, and let a rival take it over:
    // exercises `ClaimResponse.mode == "take_over_expired"`.
    srv.advance(SignedDuration::from_mins(5));
    let takeover = srv
        .check(
            "claimTask",
            Req::post(format!("/v1/tasks/{main_id}/claim"))
                .agent("mac:worker-2")
                .key(srv.fresh_key())
                .json(&json!({"lease": "5m"})),
            StatusCode::OK,
            Some(rec),
        )
        .await
        .json();
    assert_eq!(takeover["mode"], "take_over_expired");
    assert_eq!(takeover["repeat"], "new");
    let token_takeover = takeover["token"].as_str().unwrap().to_owned();

    // Original holder's stale token -> 409 (code 4: LeaseLost); missing task -> 404; bad lease -> 422.
    let bad_token = "ab".repeat(32);
    let lost = srv
        .check(
            "renewTask",
            Req::post(format!("/v1/tasks/{main_id}/renew"))
                .key(srv.fresh_key())
                .json(&json!({"token": token1})),
            StatusCode::CONFLICT,
            Some(rec),
        )
        .await
        .json();
    assert_eq!(lost["code"], 4);
    srv.check(
        "renewTask",
        Req::post("/v1/tasks/uwb-999/renew")
            .key(srv.fresh_key())
            .json(&json!({"token": bad_token})),
        StatusCode::NOT_FOUND,
        Some(rec),
    )
    .await;
    srv.check(
        "renewTask",
        Req::post(format!("/v1/tasks/{main_id}/renew"))
            .key(srv.fresh_key())
            .json(&json!({"token": token_takeover, "lease": "0s"})),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;

    token_takeover
}

async fn exercise_release(
    srv: &LiveServer,
    rec: &mut CoverageRecorder,
    main_id: &str,
    token_takeover: &str,
) {
    // 15. releaseTask: POST /v1/tasks/{id}/release (200 with note, 409, 404, 422)
    let release_body =
        json!({"token": token_takeover, "note": "handing off", "note_kind": "report"});
    CONTRACT
        .validate_request_body("releaseTask", "application/json", &release_body)
        .unwrap();
    srv.check(
        "releaseTask",
        Req::post(format!("/v1/tasks/{main_id}/release"))
            .agent("mac:worker-2")
            .key(srv.fresh_key())
            .json(&release_body),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    // Releasing again with the dead token -> 409 (code 4).
    srv.check(
        "releaseTask",
        Req::post(format!("/v1/tasks/{main_id}/release"))
            .key(srv.fresh_key())
            .json(&json!({"token": token_takeover})),
        StatusCode::CONFLICT,
        Some(rec),
    )
    .await;
    srv.check(
        "releaseTask",
        Req::post("/v1/tasks/uwb-999/release")
            .key(srv.fresh_key())
            .json(&json!({"token": token_takeover})),
        StatusCode::NOT_FOUND,
        Some(rec),
    )
    .await;
    srv.check(
        "releaseTask",
        Req::post(format!("/v1/tasks/{main_id}/release"))
            .key(srv.fresh_key())
            .json(&json!({})),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;
}

async fn exercise_claim_next(srv: &LiveServer, rec: &mut CoverageRecorder) -> (String, String) {
    // 16. claimNext: POST /v1/claims (200 with body & with empty body, 404 no ready task, 422)
    let next_body = json!({"project": "uwb", "labels": ["rf"], "lease": "5m"});
    CONTRACT
        .validate_request_body("claimNext", "application/json", &next_body)
        .unwrap();
    let claimed_next = srv
        .check(
            "claimNext",
            Req::post("/v1/claims")
                .agent("mac:worker-2")
                .key(srv.fresh_key())
                .json(&next_body),
            StatusCode::OK,
            Some(rec),
        )
        .await
        .json();
    let next_id = claimed_next["task"].as_str().unwrap().to_owned();
    let next_token = claimed_next["token"].as_str().unwrap().to_owned();

    // Empty body on claimNext (`requestBody.required: false`) claims another ready task.
    let claimed_empty = srv
        .check(
            "claimNext",
            Req::post("/v1/claims")
                .agent("mac:worker-3")
                .key(srv.fresh_key()),
            StatusCode::OK,
            Some(rec),
        )
        .await
        .json();
    let empty_claimed_id = claimed_empty["task"].as_str().unwrap().to_owned();

    // Force-block a task another agent holds -> 200 (TaskView), then unblock it.
    let forced_block = srv
        .check(
            "blockTask",
            Req::post(format!("/v1/tasks/{empty_claimed_id}/block"))
                .agent("mac:orch")
                .key(srv.fresh_key())
                .json(&json!({"force": true, "on": "person", "reason": "paused by orchestrator"})),
            StatusCode::OK,
            Some(rec),
        )
        .await
        .json();
    assert!(
        forced_block.get("token").is_none(),
        "TaskView must never carry a claim token"
    );
    srv.check(
        "unblockTask",
        Req::post(format!("/v1/tasks/{empty_claimed_id}/unblock")).key(srv.fresh_key()),
        StatusCode::OK,
        Some(rec),
    )
    .await;

    // No ready task matching label -> 404 (code 2).
    srv.check(
        "claimNext",
        Req::post("/v1/claims")
            .key(srv.fresh_key())
            .json(&json!({"labels": ["nonexistent-label"]})),
        StatusCode::NOT_FOUND,
        Some(rec),
    )
    .await;
    srv.check(
        "claimNext",
        Req::post("/v1/claims")
            .key(srv.fresh_key())
            .json(&json!({"lease": "99h"})),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;

    (next_id, next_token)
}

async fn exercise_block_and_unblock(
    srv: &LiveServer,
    rec: &mut CoverageRecorder,
    next_id: &str,
    next_token: &str,
) {
    let bad_token = "ab".repeat(32);
    // 17. blockTask & 18. unblockTask: POST /v1/tasks/{id}/block & /unblock
    // Rival cannot block without force/token -> 409 (code 3); wrong token -> 409 (code 4).
    srv.check(
        "blockTask",
        Req::post(format!("/v1/tasks/{next_id}/block"))
            .agent("mac:rival")
            .key(srv.fresh_key())
            .json(&json!({"on": "person", "reason": "need review"})),
        StatusCode::CONFLICT,
        Some(rec),
    )
    .await;
    srv.check(
        "blockTask",
        Req::post(format!("/v1/tasks/{next_id}/block"))
            .key(srv.fresh_key())
            .json(&json!({"token": bad_token, "on": "person", "reason": "wrong token"})),
        StatusCode::CONFLICT,
        Some(rec),
    )
    .await;
    let block_body = json!({"token": next_token, "on": "external", "reason": "waiting on vendor"});
    CONTRACT
        .validate_request_body("blockTask", "application/json", &block_body)
        .unwrap();
    srv.check(
        "blockTask",
        Req::post(format!("/v1/tasks/{next_id}/block"))
            .agent("mac:worker-2")
            .key(srv.fresh_key())
            .json(&block_body),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    srv.check(
        "blockTask",
        Req::post("/v1/tasks/uwb-999/block")
            .key(srv.fresh_key())
            .json(&json!({"on": "person", "reason": "missing"})),
        StatusCode::NOT_FOUND,
        Some(rec),
    )
    .await;
    srv.check(
        "blockTask",
        Req::post(format!("/v1/tasks/{next_id}/block"))
            .key(srv.fresh_key())
            .json(&json!({"token": bad_token, "force": true, "on": "person", "reason": "both"})),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;

    // List blocked tasks (validates `BlockedView` in `TaskList`).
    srv.check(
        "listTasks",
        Req::get("/v1/tasks?status=blocked&project=uwb"),
        StatusCode::OK,
        Some(rec),
    )
    .await;

    srv.check(
        "unblockTask",
        Req::post(format!("/v1/tasks/{next_id}/unblock")).key(srv.fresh_key()),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    // Already open -> 422; missing -> 404.
    srv.check(
        "unblockTask",
        Req::post(format!("/v1/tasks/{next_id}/unblock")).key(srv.fresh_key()),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;
    srv.check(
        "unblockTask",
        Req::post("/v1/tasks/uwb-999/unblock").key(srv.fresh_key()),
        StatusCode::NOT_FOUND,
        Some(rec),
    )
    .await;
}

async fn exercise_close(
    srv: &LiveServer,
    rec: &mut CoverageRecorder,
    next_id: &str,
    extra_id: &str,
) {
    let bad_token = "ab".repeat(32);
    // 19. closeTask & 20. reopenTask: POST /v1/tasks/{id}/close & /reopen
    let close_claim = srv
        .check(
            "claimTask",
            Req::post(format!("/v1/tasks/{next_id}/claim"))
                .agent("mac:closer")
                .key(srv.fresh_key()),
            StatusCode::OK,
            Some(rec),
        )
        .await
        .json();
    let close_token = close_claim["token"].as_str().unwrap().to_owned();
    // Rival close without force -> 409 (code 3); wrong token -> 409 (code 4).
    srv.check(
        "closeTask",
        Req::post(format!("/v1/tasks/{next_id}/close"))
            .agent("mac:rival")
            .key(srv.fresh_key())
            .json(&json!({"outcome": "wontfix"})),
        StatusCode::CONFLICT,
        Some(rec),
    )
    .await;
    srv.check(
        "closeTask",
        Req::post(format!("/v1/tasks/{next_id}/close"))
            .key(srv.fresh_key())
            .json(&json!({"token": bad_token, "outcome": "done"})),
        StatusCode::CONFLICT,
        Some(rec),
    )
    .await;
    let close_body =
        json!({"token": close_token, "outcome": "done", "report": "Fixed and verified."});
    CONTRACT
        .validate_request_body("closeTask", "application/json", &close_body)
        .unwrap();
    srv.check(
        "closeTask",
        Req::post(format!("/v1/tasks/{next_id}/close"))
            .agent("mac:closer")
            .key(srv.fresh_key())
            .json(&close_body),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    srv.check(
        "closeTask",
        Req::post("/v1/tasks/uwb-999/close")
            .key(srv.fresh_key())
            .json(&json!({"outcome": "wontfix"})),
        StatusCode::NOT_FOUND,
        Some(rec),
    )
    .await;
    srv.check(
        "closeTask",
        Req::post(format!("/v1/tasks/{extra_id}/close"))
            .key(srv.fresh_key())
            .json(&json!({"outcome": "done"})),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;
}

async fn exercise_duplicate_and_reopen(
    srv: &LiveServer,
    rec: &mut CoverageRecorder,
    main_id: &str,
    next_id: &str,
) {
    // Close a task as `duplicate` (with a `duplicates` edge) and verify `unlinkTask`
    // refuses to remove that edge (422, code 1).
    let dup_task = srv
        .check(
            "createTask",
            Req::post("/v1/tasks")
                .key(srv.fresh_key())
                .json(&json!({"project": "uwb", "title": "Duplicate work"})),
            StatusCode::CREATED,
            Some(rec),
        )
        .await
        .json();
    let dup_id = dup_task["id"].as_str().unwrap().to_owned();
    srv.check(
        "linkTask",
        Req::post(format!("/v1/tasks/{dup_id}/links"))
            .key(srv.fresh_key())
            .json(&json!({"kind": "duplicates", "to": main_id})),
        StatusCode::CREATED,
        Some(rec),
    )
    .await;
    srv.check(
        "closeTask",
        Req::post(format!("/v1/tasks/{dup_id}/close"))
            .key(srv.fresh_key())
            .json(&json!({"outcome": "duplicate"})),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    srv.check(
        "unlinkTask",
        Req::delete(format!("/v1/tasks/{dup_id}/links/duplicates/{main_id}")).key(srv.fresh_key()),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;

    // listTasks on closed task (validates `outcome` & `report` in TaskView), plus 422 filter.
    srv.check(
        "listTasks",
        Req::get("/v1/tasks?status=closed&status=open&project=uwb"),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    srv.check(
        "listTasks",
        Req::get("/v1/tasks?status=bogus"),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;

    let reopen_body = json!({"why": "regression observed"});
    CONTRACT
        .validate_request_body("reopenTask", "application/json", &reopen_body)
        .unwrap();
    srv.check(
        "reopenTask",
        Req::post(format!("/v1/tasks/{next_id}/reopen"))
            .key(srv.fresh_key())
            .json(&reopen_body),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    srv.check(
        "reopenTask",
        Req::post(format!("/v1/tasks/{next_id}/reopen"))
            .key(srv.fresh_key())
            .json(&reopen_body),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;
    srv.check(
        "reopenTask",
        Req::post("/v1/tasks/uwb-999/reopen")
            .key(srv.fresh_key())
            .json(&reopen_body),
        StatusCode::NOT_FOUND,
        Some(rec),
    )
    .await;
}

async fn exercise_show(srv: &LiveServer, rec: &mut CoverageRecorder, main_id: &str) {
    // 21. showTask: GET /v1/tasks/{id} (200 plain, notes, events with agent & reaper actors, 404, 422)
    srv.check(
        "showTask",
        Req::get(format!("/v1/tasks/{main_id}")),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    let detail = srv
        .check(
            "showTask",
            Req::get(format!("/v1/tasks/{main_id}?notes=true&events=true")),
            StatusCode::OK,
            Some(rec),
        )
        .await
        .json();
    let events = detail["events"].as_array().unwrap();
    assert!(
        events.iter().any(|e| e["actor"].get("agent").is_some()),
        "expected an agent actor in history: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| e["actor"].get("system") == Some(&json!("reaper"))),
        "expected a system reaper actor in history: {events:?}"
    );
    let missing_show = srv
        .check(
            "showTask",
            Req::get("/v1/tasks/uwb-999"),
            StatusCode::NOT_FOUND,
            Some(rec),
        )
        .await
        .json();
    assert_eq!(missing_show["task"], "uwb-999");
    srv.check(
        "showTask",
        Req::get("/v1/tasks/NOT-AN-ID"),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;
}

async fn exercise_subscriptions(srv: &LiveServer, rec: &mut CoverageRecorder) {
    // 22. subscribe & 23. unsubscribe: POST and DELETE /v1/subscriptions, as the caller.
    let sub_body = json!({
        "project": "uwb",
        "notices": ["ready", "closed", "claimed", "health"],
        "expires_at": "2027-06-01T00:00:00Z"
    });
    CONTRACT
        .validate_request_body("subscribe", "application/json", &sub_body)
        .unwrap();
    let subscribed = srv
        .check(
            "subscribe",
            Req::post("/v1/subscriptions")
                .key(srv.fresh_key())
                .agent("mac:watcher")
                .json(&sub_body),
            StatusCode::OK,
            Some(rec),
        )
        .await;
    assert_eq!(subscribed.json()["agent"], "mac:watcher");
    // Default notices, global (no project, no expires_at).
    srv.check(
        "subscribe",
        Req::post("/v1/subscriptions")
            .key(srv.fresh_key())
            .agent("mac:watcher")
            .json(&json!({})),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    // Added to: the kinds and the end it had are kept.
    let add = json!({"project": "uwb", "notices": ["step"], "add": true});
    CONTRACT
        .validate_request_body("subscribe", "application/json", &add)
        .unwrap();
    let added = srv
        .check(
            "subscribe",
            Req::post("/v1/subscriptions")
                .key(srv.fresh_key())
                .agent("mac:watcher")
                .json(&add),
            StatusCode::OK,
            Some(rec),
        )
        .await
        .json();
    assert_eq!(
        added["notices"],
        json!(["ready", "closed", "claimed", "health", "step"])
    );
    assert_eq!(added["expires_at"], "2027-06-01T00:00:00Z");
    exercise_list_subscriptions(srv, rec).await;
    // A body can't name another agent, nor a kind only a claim's holder is sent.
    for refused in [
        json!({"address": "mac:other"}),
        json!({"notices": ["lease_expiring"]}),
        json!({"add": true, "expires_at": "2027-06-01T00:00:00Z"}),
    ] {
        srv.check(
            "subscribe",
            Req::post("/v1/subscriptions")
                .key(srv.fresh_key())
                .json(&refused),
            StatusCode::UNPROCESSABLE_ENTITY,
            Some(rec),
        )
        .await;
    }

    srv.check(
        "unsubscribe",
        Req::delete("/v1/subscriptions?project=uwb")
            .key(srv.fresh_key())
            .agent("mac:watcher"),
        StatusCode::NO_CONTENT,
        Some(rec),
    )
    .await;
    srv.check(
        "unsubscribe",
        Req::delete("/v1/subscriptions")
            .key(srv.fresh_key())
            .agent("mac:watcher"),
        StatusCode::NO_CONTENT,
        Some(rec),
    )
    .await;
    srv.check(
        "unsubscribe",
        Req::delete("/v1/subscriptions?project=NOT-A-KEY").key(srv.fresh_key()),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;
}

/// The caller's own subscriptions (listSubscriptions), after `exercise_subscriptions`
/// subscribed `mac:watcher` to `uwb` and to every project.
async fn exercise_list_subscriptions(srv: &LiveServer, rec: &mut CoverageRecorder) {
    // The caller's own subscriptions: every project's first, then by project; never another
    // agent's.
    let listed = srv
        .check(
            "listSubscriptions",
            Req::get("/v1/subscriptions").agent("mac:watcher"),
            StatusCode::OK,
            Some(rec),
        )
        .await;
    let listed = listed.json();
    let listed = listed["subscriptions"].as_array().unwrap();
    assert_eq!(listed.len(), 2, "{listed:?}");
    assert!(listed[0].get("project").is_none(), "{listed:?}");
    assert_eq!(listed[1]["project"], "uwb");
    assert!(listed.iter().all(|s| s["agent"] == "mac:watcher"));
    let others = srv
        .check(
            "listSubscriptions",
            Req::get("/v1/subscriptions").agent("mac:someone-else"),
            StatusCode::OK,
            Some(rec),
        )
        .await;
    assert_eq!(others.json(), json!({"subscriptions": []}));
    srv.check(
        "listSubscriptions",
        Req::get("/v1/subscriptions").no_token(),
        StatusCode::UNAUTHORIZED,
        Some(rec),
    )
    .await;
    srv.check(
        "listSubscriptions",
        Req::get("/v1/subscriptions?project=uwb"),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;
}

/// A Beads file and a Markdown plan, each into a project of its own on the real database, and
/// each line of the first against the schema `openapi.yaml` gives it.
async fn check_converted_imports(srv: &LiveServer, rec: &mut CoverageRecorder) {
    let beads = include_str!("../../../tests/fixtures/import/beads.jsonl");
    let plan = include_str!("../../../tests/fixtures/import/plan.md");
    let line =
        "/paths/~1v1~1import/post/requestBody/content/application~1x-beads-ndjson/itemSchema";
    for issue in beads.lines().filter(|line| !line.contains("\"memory\"")) {
        let issue: Value = serde_json::from_str(issue).unwrap();
        validate_json(CONTRACT.validator(line), &issue, "a Beads issue").unwrap();
    }
    for (query, media, body, tasks, links) in [
        (
            "from=beads&project=frombeads",
            "application/x-beads-ndjson",
            beads,
            10,
            8,
        ),
        (
            "from=markdown&project=fromplan",
            "text/markdown",
            plan,
            10,
            11,
        ),
    ] {
        let request = Req::post(format!("/v1/import?{query}"))
            .key(srv.fresh_key())
            .header("content-type", media)
            .raw(body);
        let reply = srv
            .check("importTasks", request, StatusCode::OK, Some(rec))
            .await
            .json();
        assert_eq!(
            (&reply["tasks"], &reply["links"]),
            (&json!(tasks), &json!(links))
        );
        assert!(!reply["left_out"].as_array().unwrap().is_empty(), "{reply}");
    }
}

async fn exercise_unimplemented_error_paths(
    srv: &LiveServer,
    rec: &mut CoverageRecorder,
    main_id: &str,
) {
    // Export returns 200 NDJSON with every project, task, link and note.
    srv.check(
        "exportTasks",
        Req::get("/v1/export").no_token(),
        StatusCode::UNAUTHORIZED,
        Some(rec),
    )
    .await;
    srv.check(
        "exportTasks",
        Req::get("/v1/export"),
        StatusCode::OK,
        Some(rec),
    )
    .await;

    let graph = Req::get(format!("/v1/tasks/{main_id}/graph"));
    srv.check(
        "graphTask",
        graph.clone().no_token(),
        StatusCode::UNAUTHORIZED,
        Some(rec),
    )
    .await;
    srv.check("graphTask", graph, StatusCode::OK, Some(rec))
        .await;
    let project = main_id.split_once('-').unwrap().0;
    let graph = Req::get(format!("/v1/projects/{project}/graph"));
    srv.check(
        "graphProject",
        graph.clone().no_token(),
        StatusCode::UNAUTHORIZED,
        Some(rec),
    )
    .await;
    srv.check("graphProject", graph, StatusCode::OK, Some(rec))
        .await;
    check_roadmap(srv, project, rec).await;

    let import = Req::post("/v1/import")
        .key(srv.fresh_key())
        .header("content-type", "application/x-ndjson");
    srv.check(
        "importTasks",
        import.clone().no_token(),
        StatusCode::UNAUTHORIZED,
        Some(rec),
    )
    .await;
    srv.check(
        "importTasks",
        import.clone().raw(b"{}".to_vec()),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;
    srv.check(
        "importTasks",
        import.raw(Vec::new()),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    check_converted_imports(srv, rec).await;

    // The remaining stubs still validate authentication and their Problem responses.
    for (op_id, status, _) in UNIMPLEMENTED_SUCCESS {
        let op = &CONTRACT.operations[op_id];
        let mut req = op.request();
        if op.method == "POST" {
            req = req.key(srv.fresh_key()).json(&json!({}));
        }
        let current_status = StatusCode::from_u16(status).unwrap();
        srv.check(
            op_id,
            req.clone().no_token(),
            StatusCode::UNAUTHORIZED,
            Some(rec),
        )
        .await;
        srv.check(op_id, req, current_status, Some(rec)).await;
    }
}

/// The inbox, the push target and the stream (R4), each with its 2xx and its refusals.
async fn exercise_notices(srv: &LiveServer, rec: &mut CoverageRecorder) {
    // 30–34. The inbox, the push target and the stream (R4).
    let notices: [(&str, Req, StatusCode); 9] = [
        (
            "listInbox",
            Req::get("/v1/inbox?after=0&wait=1s"),
            StatusCode::OK,
        ),
        // `after` is a number and `wait` at most 60 seconds: bad input otherwise (K11's audit).
        (
            "listInbox",
            Req::get("/v1/inbox?wait=61s"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "listInbox",
            Req::get("/v1/inbox?after=-1"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "markInboxRead",
            Req::post("/v1/inbox/read")
                .key(srv.fresh_key())
                .json(&json!({"through": 0})),
            StatusCode::OK,
        ),
        (
            "setPush",
            Req::post("/v1/push")
                .key(srv.fresh_key())
                .json(&json!({"target": "rex"})),
            StatusCode::OK,
        ),
        ("getPush", Req::get("/v1/push"), StatusCode::OK),
        // Set only if unset: the caller has `rex`, so it is kept and answered.
        (
            "setPush",
            Req::post("/v1/push")
                .key(srv.fresh_key())
                .json(&json!({"target": "rex", "if_unset": true})),
            StatusCode::OK,
        ),
        (
            "setPush",
            Req::post("/v1/push")
                .key(srv.fresh_key())
                .json(&json!({"target": "webhook:nowhere"})),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "clearPush",
            Req::delete("/v1/push").key(srv.fresh_key()),
            StatusCode::NO_CONTENT,
        ),
    ];
    for (op_id, req, status) in notices {
        srv.check(
            op_id,
            req.clone().no_token(),
            StatusCode::UNAUTHORIZED,
            Some(rec),
        )
        .await;
        srv.check(op_id, req, status, Some(rec)).await;
    }
    srv.check(
        "streamEvents",
        Req::get("/v1/stream").no_token(),
        StatusCode::UNAUTHORIZED,
        Some(rec),
    )
    .await;
    // From the start of the feed, so the changes made above are streamed at once.
    let streamed = srv
        .check_stream(
            "streamEvents",
            Req::get("/v1/stream").header("last-event-id", "0.0"),
            true,
            rec,
        )
        .await;
    assert!(streamed.text().contains("\ndata: "), "{}", streamed.text());
}

/// The agents list (GitHub #225), and a passive read (#218) that leaves its agent unseen.
async fn exercise_agents(srv: &LiveServer, rec: &mut CoverageRecorder) {
    // Every machine's agents, whichever machine asks; each with the tasks it holds.
    let listed = srv
        .check(
            "listAgents",
            Req::get("/v1/agents").debian("debian:lister"),
            StatusCode::OK,
            Some(rec),
        )
        .await
        .json();
    let agents = listed["agents"].as_array().unwrap();
    assert!(agents.iter().any(|a| a["machine"] == "mac"), "{listed}");
    assert!(agents.iter().all(|a| a["claims"].is_array()), "{listed}");
    // A passive read answers and records nobody.
    let passive = srv
        .check(
            "listAgents",
            Req::get("/v1/agents?retired=true")
                .agent("mac:passive-reader")
                .header("muster-agent-passive", "true"),
            StatusCode::OK,
            Some(rec),
        )
        .await
        .json();
    assert!(
        passive["agents"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["agent"] != "mac:passive-reader"),
        "{passive}"
    );
    for (req, status) in [
        (
            Req::get("/v1/agents?retired=maybe"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (Req::get("/v1/agents").no_token(), StatusCode::UNAUTHORIZED),
    ] {
        srv.check("listAgents", req, status, Some(rec)).await;
    }
    exercise_agents_watching(srv, rec).await;
}

/// What each agent watches (GitHub #573): the projects its live subscriptions name, and
/// whether one is for every project. A subscription to `health` alone names nothing, a
/// lapsed one is not live, and every listed agent gets both fields, `[]` and `false` when it
/// watches none.
async fn exercise_agents_watching(srv: &LiveServer, rec: &mut CoverageRecorder) {
    // Each agent subscribes as itself, which also records it.
    let subscriptions = [
        ("mac:two-projects", json!({"project": "uwb"})),
        (
            "mac:two-projects",
            json!({"project": "other", "notices": ["ready"]}),
        ),
        ("mac:every-project", json!({})),
        // `health` beside another kind still counts, and so does a named project beside a
        // subscription to every one.
        (
            "mac:both",
            json!({"project": "uwb", "notices": ["ready", "health"]}),
        ),
        ("mac:both", json!({})),
        (
            "mac:health-only",
            json!({"project": "uwb", "notices": ["health"]}),
        ),
        ("mac:health-everywhere", json!({"notices": ["health"]})),
        (
            "mac:lapsed",
            json!({"project": "uwb", "expires_at": "2000-01-01T00:00:00Z"}),
        ),
        ("mac:lapsed", json!({"expires_at": "2000-01-01T00:00:00Z"})),
    ];
    for (agent, body) in &subscriptions {
        CONTRACT
            .validate_request_body("subscribe", "application/json", body)
            .unwrap();
        srv.check(
            "subscribe",
            Req::post("/v1/subscriptions")
                .key(srv.fresh_key())
                .agent(*agent)
                .json(body),
            StatusCode::OK,
            Some(rec),
        )
        .await;
    }
    // A worker with no subscription is listed too, for the request it makes.
    srv.check(
        "listProjects",
        Req::get("/v1/projects").agent("mac:worker-none"),
        StatusCode::OK,
        Some(rec),
    )
    .await;
    let listed = srv
        .check(
            "listAgents",
            Req::get("/v1/agents").debian("debian:lister"),
            StatusCode::OK,
            Some(rec),
        )
        .await
        .json();
    let agents = listed["agents"].as_array().unwrap();
    // Both fields for every agent, whatever it watches.
    for agent in agents {
        assert!(
            agent["watching"].is_array() && agent["watching_every_project"].is_boolean(),
            "{agent}"
        );
    }
    let watching = |id: &str| {
        let agent = agents
            .iter()
            .find(|a| a["agent"] == id)
            .unwrap_or_else(|| panic!("{id} is not listed: {listed}"));
        (
            agent["watching"].clone(),
            agent["watching_every_project"].clone(),
        )
    };
    assert_eq!(
        watching("mac:two-projects"),
        (json!(["other", "uwb"]), json!(false))
    );
    assert_eq!(watching("mac:every-project"), (json!([]), json!(true)));
    assert_eq!(watching("mac:both"), (json!(["uwb"]), json!(true)));
    assert_eq!(watching("mac:health-only"), (json!([]), json!(false)));
    assert_eq!(watching("mac:health-everywhere"), (json!([]), json!(false)));
    assert_eq!(watching("mac:lapsed"), (json!([]), json!(false)));
    assert_eq!(watching("mac:worker-none"), (json!([]), json!(false)));
}

/// The machines row (GitHub #227): a machine reports its load for itself, and every machine
/// is listed. A figure that can't be one, or a field that isn't a figure, is refused.
async fn exercise_machines(srv: &LiveServer, rec: &mut CoverageRecorder) {
    let report = json!({
        "cpus": 16, "load": 2.5, "cpu_pressure": 1.5,
        "memory_total_mib": 64000, "memory_available_mib": 20000, "memory_pressure": 0.25,
        "swap_total_mib": 8192, "swap_used_mib": 100,
        "disk_total_mib": 1_900_000, "disk_free_mib": 700_000,
        "gpus": [{"busy_percent": 87, "memory_used_mib": 6000, "memory_total_mib": 8192}]
    });
    let kept = srv
        .check(
            "reportMachine",
            Req::post("/v1/machines")
                .debian("debian:muster-host")
                .key(srv.fresh_key())
                .json(&report),
            StatusCode::OK,
            Some(rec),
        )
        .await
        .json();
    assert_eq!(kept["machine"], "debian", "{kept}");
    let mut bad = report.clone();
    bad["processes"] = json!(["cargo build"]);
    srv.check(
        "reportMachine",
        Req::post("/v1/machines").key(srv.fresh_key()).json(&bad),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;
    let listed = srv
        .check(
            "listMachines",
            Req::get("/v1/machines"),
            StatusCode::OK,
            Some(rec),
        )
        .await
        .json();
    let machines = listed["machines"].as_array().unwrap();
    assert_eq!(machines.len(), 1, "{listed}");
    assert_eq!(machines[0]["samples"][0], kept["samples"][0], "{listed}");
    for (req, status) in [
        (
            Req::get("/v1/machines?since=yesterday"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            Req::get("/v1/machines").no_token(),
            StatusCode::UNAUTHORIZED,
        ),
    ] {
        srv.check("listMachines", req, status, Some(rec)).await;
    }
}

fn assert_spec_completeness(rec: &CoverageRecorder) {
    // ---- Completeness assertion -----------------------------------------------------
    // Every operation in `openapi.yaml` must have been exercised and validated above.
    let spec_ops: BTreeSet<&str> = CONTRACT.operations.keys().map(String::as_str).collect();
    let covered_ops: BTreeSet<&str> = rec.seen.keys().map(String::as_str).collect();
    let missing: Vec<&str> = spec_ops.difference(&covered_ops).copied().collect();
    let extra: Vec<&str> = covered_ops.difference(&spec_ops).copied().collect();
    assert!(
        missing.is_empty(),
        "openapi.yaml operation(s) have no contract test case: {missing:?}"
    );
    assert!(
        extra.is_empty(),
        "contract test recorded operation(s) absent from openapi.yaml: {extra:?}"
    );

    // Every implemented operation must have had its declared 2xx success status validated.
    let unimplemented_ids: BTreeSet<&str> =
        UNIMPLEMENTED_SUCCESS.iter().map(|(id, ..)| *id).collect();
    for (op_id, op) in &CONTRACT.operations {
        let declared_2xx: u16 = CONTRACT
            .doc
            .pointer(&format!("{}/responses", op.pointer))
            .and_then(Value::as_object)
            .unwrap()
            .keys()
            .find_map(|s| {
                s.parse::<u16>()
                    .ok()
                    .filter(|code| (200..300).contains(code))
            })
            .unwrap_or_else(|| panic!("{op_id}: no 2xx response declared in openapi.yaml"));

        let statuses = &rec.seen[op_id];
        if unimplemented_ids.contains(op_id.as_str()) {
            assert!(
                !statuses.contains(&declared_2xx),
                "{op_id} now answers {declared_2xx}: remove it from UNIMPLEMENTED_SUCCESS and un-ignore its 200 contract test"
            );
        } else {
            assert!(
                statuses.contains(&declared_2xx),
                "{op_id}: declared success status {declared_2xx} was never validated (saw {statuses:?})"
            );
        }
    }
}

// ---- Cross-Cutting Auth, Precondition, Busy, and Version Header Contracts -----------

/// A model, a launcher or a run past its bound (`muster_api::MAX_AGENT_MODEL_LEN`,
/// `MAX_AGENT_LAUNCHER_LEN`, `MAX_AGENT_RUN_LEN`) -> 422 (code 1), as the document's
/// `maxLength` says.
#[tokio::test]
async fn a_model_launcher_or_run_past_its_bound_conforms_to_problem_contract() {
    let srv = LiveServer::start().await;
    let long_model = "m".repeat(muster_api::MAX_AGENT_MODEL_LEN + 1);
    srv.check(
        "listTasks",
        Req::get("/v1/tasks").header("muster-agent-model", &long_model),
        StatusCode::UNPROCESSABLE_ENTITY,
        None,
    )
    .await;
    let long_launcher = "l".repeat(muster_api::MAX_AGENT_LAUNCHER_LEN + 1);
    srv.check(
        "listTasks",
        Req::get("/v1/tasks").header("muster-agent-launcher", &long_launcher),
        StatusCode::UNPROCESSABLE_ENTITY,
        None,
    )
    .await;
    let long_run = "r".repeat(muster_api::MAX_AGENT_RUN_LEN + 1);
    srv.check(
        "listTasks",
        Req::get("/v1/tasks").header("muster-agent-run", &long_run),
        StatusCode::UNPROCESSABLE_ENTITY,
        None,
    )
    .await;
    // An orchestrator that is no agent's id, as the document's `pattern` says.
    srv.check(
        "listTasks",
        Req::get("/v1/tasks").header("muster-agent-orchestrator", "orch"),
        StatusCode::UNPROCESSABLE_ENTITY,
        None,
    )
    .await;
}

#[tokio::test]
async fn auth_and_agent_header_errors_conform_to_problem_contract() {
    let srv = LiveServer::start().await;

    // Missing Authorization -> 401 (code 8) + WWW-Authenticate: Bearer.
    srv.check(
        "listTasks",
        Req::get("/v1/tasks").no_token(),
        StatusCode::UNAUTHORIZED,
        None,
    )
    .await;

    // Malformed Authorization -> 401 (code 8).
    srv.check(
        "listTasks",
        Req::get("/v1/tasks")
            .no_token()
            .header("authorization", "Basic dXNlcjpwYXNz"),
        StatusCode::UNAUTHORIZED,
        None,
    )
    .await;

    // Unknown bearer token -> 401 (code 8).
    srv.check(
        "listTasks",
        Req::get("/v1/tasks").token("wrong-token"),
        StatusCode::UNAUTHORIZED,
        None,
    )
    .await;

    // Agent machine != token machine -> 401 (code 8).
    srv.check(
        "listTasks",
        Req::get("/v1/tasks").agent("debian:w1"),
        StatusCode::UNAUTHORIZED,
        None,
    )
    .await;

    // Matching debian token + debian agent -> 200.
    srv.check(
        "listTasks",
        Req::get("/v1/tasks")
            .debian("debian:w1")
            .header("muster-agent-kind", "claude")
            .header("muster-agent-model", "opus")
            .header("muster-agent-run", "run-1")
            .header("muster-cli-version", musterd::MIN_CLI_VERSION),
        StatusCode::OK,
        None,
    )
    .await;

    // Missing Muster-Agent -> 422 (code 1).
    srv.check(
        "listTasks",
        Req::get("/v1/tasks").no_agent(),
        StatusCode::UNPROCESSABLE_ENTITY,
        None,
    )
    .await;

    // Malformed Muster-Agent -> 422 (code 1).
    srv.check(
        "listTasks",
        Req::get("/v1/tasks").agent("not-an-agent"),
        StatusCode::UNPROCESSABLE_ENTITY,
        None,
    )
    .await;

    // Malformed Muster-Agent-Kind -> 422 (code 1).
    srv.check(
        "listTasks",
        Req::get("/v1/tasks").header("muster-agent-kind", "robot"),
        StatusCode::UNPROCESSABLE_ENTITY,
        None,
    )
    .await;

    // Unallowed Tailscale peer -> 401 (code 8).
    let refused_peer = LiveServer::start_with(
        FixedPeers::new().with(IpAddr::V4(Ipv4Addr::LOCALHOST), "intruder", Some(OWNER)),
        true,
    )
    .await;
    refused_peer
        .check(
            "listTasks",
            Req::get("/v1/tasks"),
            StatusCode::UNAUTHORIZED,
            None,
        )
        .await;

    // Unknown peer -> 401 (code 8).
    let unknown_peer = LiveServer::start_with(FixedPeers::new(), true).await;
    unknown_peer
        .check(
            "listTasks",
            Req::get("/v1/tasks"),
            StatusCode::UNAUTHORIZED,
            None,
        )
        .await;

    // Unreachable Tailscale WhoIs daemon -> 503 (code 6, Unreachable).
    let failing_whois = LiveServer::start_with(
        FixedPeers::new().failing(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        true,
    )
    .await;
    let unreachable = failing_whois
        .check(
            "listTasks",
            Req::get("/v1/tasks"),
            StatusCode::SERVICE_UNAVAILABLE,
            None,
        )
        .await;
    assert_eq!(unreachable.json()["code"], 6);
}

/// Verifies `openapi.yaml` declares global bearer security (`machineToken`) with no
/// per-operation opt-out, and that EVERY operation in `openapi.yaml` rejects both missing
/// and invalid bearer tokens with HTTP 401 + `WWW-Authenticate: Bearer` + valid `Problem`.
#[tokio::test]
async fn every_spec_operation_requires_bearer_auth() {
    assert_eq!(
        CONTRACT.doc["security"],
        json!([{"machineToken": []}]),
        "openapi.yaml must require machineToken globally"
    );
    assert_eq!(
        CONTRACT
            .doc
            .pointer("/components/securitySchemes/machineToken/type"),
        Some(&json!("http"))
    );
    assert_eq!(
        CONTRACT
            .doc
            .pointer("/components/securitySchemes/machineToken/scheme"),
        Some(&json!("bearer"))
    );

    let srv = LiveServer::start().await;
    for (op_id, op) in &CONTRACT.operations {
        let op_node = CONTRACT.doc.pointer(&op.pointer).unwrap();
        assert!(
            op_node.get("security").is_none(),
            "{op_id}: operation must not override global machineToken security"
        );
        srv.check(
            op_id,
            op.request().no_token(),
            StatusCode::UNAUTHORIZED,
            None,
        )
        .await;
        srv.check(
            op_id,
            op.request().token("invalid-machine-token"),
            StatusCode::UNAUTHORIZED,
            None,
        )
        .await;
    }
}

#[tokio::test]
async fn every_spec_operation_refuses_undeclared_query_parameters() {
    let srv = LiveServer::start().await;
    for (op_id, op) in &CONTRACT.operations {
        let mut req = op.request();
        req.uri.push_str("?undeclared=1");
        let reply = srv
            .check(op_id, req, StatusCode::UNPROCESSABLE_ENTITY, None)
            .await;
        assert_eq!(
            reply.json()["detail"],
            "unknown query parameter undeclared",
            "{op_id}"
        );
    }
}

#[tokio::test]
async fn idempotency_key_and_clock_behind_preconditions_conform_to_contract() {
    let srv = LiveServer::start().await;

    // Missing Idempotency-Key on write -> 422 (code 1).
    srv.check(
        "addProject",
        Req::post("/v1/projects").json(&json!({"key": "uwb", "name": "UWB"})),
        StatusCode::UNPROCESSABLE_ENTITY,
        None,
    )
    .await;

    // Unquoted Idempotency-Key -> 422 (code 1).
    srv.check(
        "addProject",
        Req::post("/v1/projects")
            .key("unquoted")
            .json(&json!({"key": "uwb", "name": "UWB"})),
        StatusCode::UNPROCESSABLE_ENTITY,
        None,
    )
    .await;

    // Reusing an Idempotency-Key for a different request -> 422 (code 1).
    let reused_key = srv.fresh_key();
    srv.check(
        "addProject",
        Req::post("/v1/projects")
            .key(&reused_key)
            .json(&json!({"key": "uwb", "name": "UWB"})),
        StatusCode::CREATED,
        None,
    )
    .await;
    srv.check(
        "addProject",
        Req::post("/v1/projects")
            .key(&reused_key)
            .json(&json!({"key": "other", "name": "Different"})),
        StatusCode::UNPROCESSABLE_ENTITY,
        None,
    )
    .await;

    // Clock behind change feed -> 503 Busy (code 5) with Retry-After: 1 on writes,
    // while reads still answer 200.
    srv.state.vitals().set_clock(ClockState::BehindFeed);
    let busy = srv
        .check(
            "createTask",
            Req::post("/v1/tasks")
                .key(srv.fresh_key())
                .json(&json!({"project": "uwb", "title": "Blocked by clock"})),
            StatusCode::SERVICE_UNAVAILABLE,
            None,
        )
        .await;
    assert_eq!(busy.json()["code"], 5);
    assert_eq!(busy.headers[header::RETRY_AFTER], "1");

    srv.check("listTasks", Req::get("/v1/tasks"), StatusCode::OK, None)
        .await;
}

/// A body refused before it is parsed: exit code 1, with a problem type and status of its own.
#[tokio::test]
async fn refused_bodies_conform_to_the_problem_contract() {
    let srv = LiveServer::start().await;
    let project = json!({"key": "uwb", "name": "UWB"});

    srv.check(
        "addProject",
        Req::post("/v1/projects")
            .key(srv.fresh_key())
            .raw(vec![b' '; (4 << 20) + 1]),
        StatusCode::PAYLOAD_TOO_LARGE,
        None,
    )
    .await;

    let refused = srv
        .check(
            "addProject",
            Req::post("/v1/projects")
                .key(srv.fresh_key())
                .header("content-encoding", "br")
                .json(&project),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            None,
        )
        .await;
    assert_eq!(refused.headers[header::ACCEPT_ENCODING], "zstd, gzip");
}

#[tokio::test]
async fn schema_version_header_is_optional_before_first_read_and_present_after() {
    let srv = LiveServer::start_with(
        FixedPeers::new().with(IpAddr::V4(Ipv4Addr::LOCALHOST), "host-a", Some(OWNER)),
        false,
    )
    .await;

    // Before the store has been queried for status, Muster-Schema-Version is absent,
    // which openapi.yaml explicitly allows.
    let before = srv
        .check(
            "listProjects",
            Req::get("/v1/projects"),
            StatusCode::OK,
            None,
        )
        .await;
    assert!(before.headers.get("muster-schema-version").is_none());

    // GET /v1/status reads the schema version and populates the header from then on.
    let status = srv
        .check("serverStatus", Req::get("/v1/status"), StatusCode::OK, None)
        .await;
    assert!(status.headers.get("muster-schema-version").is_some());
    CONTRACT
        .validate_response("serverStatus", &status, true)
        .unwrap();
}

// ---- Streamed Response Item Schema Validators (NDJSON & SSE) ------------------------

#[test]
fn ndjson_export_item_schema_validates_all_record_kinds_and_rejects_bad_lines() {
    let ndjson = [
        json!({
            "record": "project",
            "key": "uwb",
            "name": "UWB",
            "repos": [{"by": "remote", "url": "github.com/org/uwb"}],
            "next_number": 2,
            "created_at": "2026-11-24T00:00:00Z"
        }),
        json!({
            "record": "task",
            "schema": "muster.task/1",
            "id": "uwb-1",
            "title": "Range",
            "body": "",
            "kind": "task",
            "priority": 2,
            "status": "open",
            "labels": [],
            "acceptance": [],
            "files": [],
            "claim_epoch": 0,
            "rev": 1,
            "created_at": "2026-11-24T00:00:00Z",
            "updated_at": "2026-11-24T00:00:00Z"
        }),
        json!({
            "record": "link",
            "kind": "blocks",
            "from": "uwb-1",
            "to": "uwb-2"
        }),
        json!({
            "record": "note",
            "task": "uwb-1",
            "author": "mac:w1",
            "kind": "progress",
            "body": "ok",
            "created_at": "2026-11-24T00:00:00Z"
        }),
    ]
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join("\n")
        + "\n";

    let ok_reply = synthetic_reply(StatusCode::OK, "application/x-ndjson", ndjson.into_bytes());
    CONTRACT
        .validate_response("exportTasks", &ok_reply, true)
        .unwrap();

    // Unknown record tag -> rejected.
    let bad_tag = synthetic_reply(
        StatusCode::OK,
        "application/x-ndjson",
        br#"{"record":"unknown","id":"uwb-1"}"#.to_vec(),
    );
    assert_rejected(
        CONTRACT.validate_response("exportTasks", &bad_tag, true),
        "NDJSON line 1: schema validation failed",
    );

    // Invalid task id inside ExportLine -> rejected.
    let bad_item = synthetic_reply(
        StatusCode::OK,
        "application/x-ndjson",
        br#"{"record":"link","kind":"blocks","from":"INVALID","to":"uwb-2"}"#.to_vec(),
    );
    assert_rejected(
        CONTRACT.validate_response("exportTasks", &bad_item, true),
        "NDJSON line 1: schema validation failed",
    );
}

#[test]
fn sse_stream_item_schema_and_content_schema_validate_and_reject_bad_events() {
    let valid_data = json!({
        "cursor": "00000000000000010000",
        "entry": {
            "id": "e0000000000000001",
            "task": "uwb-1",
            "actor": {"agent": "mac:w1"},
            "verb": "created",
            "at": "2026-11-24T00:00:00Z"
        }
    });
    let sse = format!(": keepalive\n\nid: 65536.0\ndata: {valid_data}\n\n");
    let ok_reply = synthetic_reply(StatusCode::OK, "text/event-stream", sse.into_bytes());
    CONTRACT
        .validate_response("streamEvents", &ok_reply, true)
        .unwrap();

    // An event with no SSE `id` (the item's cursor, which resumes the stream) -> rejected.
    let bad_id = format!("data: {valid_data}\n\n");
    let bad_id_reply = synthetic_reply(StatusCode::OK, "text/event-stream", bad_id.into_bytes());
    assert_rejected(
        CONTRACT.validate_response("streamEvents", &bad_id_reply, true),
        "id",
    );

    // Invalid JSON inside `data` -> rejected.
    let bad_json = "id: e1\ndata: {not-json\n\n";
    let bad_json_reply = synthetic_reply(
        StatusCode::OK,
        "text/event-stream",
        bad_json.as_bytes().to_vec(),
    );
    assert_rejected(
        CONTRACT.validate_response("streamEvents", &bad_json_reply, true),
        "is not valid JSON",
    );

    // Valid JSON in `data`, but missing required `cursor` in `StreamItem` -> rejected.
    let missing_cursor = json!({
        "entry": {
            "id": "e1",
            "actor": {"system": "reaper"},
            "verb": "expired",
            "at": "2026-11-24T00:00:00Z"
        }
    });
    let bad_stream = format!("id: e1\ndata: {missing_cursor}\n\n");
    let bad_stream_reply =
        synthetic_reply(StatusCode::OK, "text/event-stream", bad_stream.into_bytes());
    assert_rejected(
        CONTRACT.validate_response("streamEvents", &bad_stream_reply, true),
        "\"cursor\" is a required property",
    );
}

// ---- Validator Bite Self-Tests (Prove Violations Always Fail) -----------------------

fn sample_valid_task() -> Value {
    json!({
        "schema": "muster.task/1",
        "id": "uwb-1",
        "title": "Test",
        "body": "",
        "kind": "task",
        "priority": 2,
        "status": "open",
        "labels": [],
        "acceptance": [],
        "files": [],
        "claim_epoch": 0,
        "rev": 1,
        "created_at": "2026-11-24T00:00:00Z",
        "updated_at": "2026-11-24T00:00:00Z"
    })
}

#[test]
fn validator_rejects_undeclared_statuses_and_schema_drift() {
    let valid_task = sample_valid_task();

    // Sanity: valid 201 passes createTask.
    let ok = synthetic_reply(
        StatusCode::CREATED,
        "application/json",
        serde_json::to_vec(&valid_task).unwrap(),
    );
    CONTRACT.validate_response("createTask", &ok, true).unwrap();

    // 1. Undeclared 2xx status: createTask declares 201, not 200.
    let wrong_2xx = synthetic_reply(
        StatusCode::OK,
        "application/json",
        serde_json::to_vec(&valid_task).unwrap(),
    );
    assert_rejected(
        CONTRACT.validate_response("createTask", &wrong_2xx, true),
        "HTTP 200 is not declared",
    );

    // 2. Undeclared error status: 400 is not in Problem's documented statuses.
    let bad_err_status = synthetic_reply(
        StatusCode::BAD_REQUEST,
        "application/problem+json",
        serde_json::to_vec(&json!({
            "type": "https://muster.local/errors/bad-input",
            "title": "Bad input or a refused rule",
            "status": 400,
            "detail": "wrong status",
            "code": 1
        }))
        .unwrap(),
    );
    assert_rejected(
        CONTRACT.validate_response("createTask", &bad_err_status, true),
        "HTTP 400 is not declared",
    );

    // 3. Renamed field: `task_id` instead of required `id`.
    let mut renamed = valid_task.clone();
    let obj = renamed.as_object_mut().unwrap();
    let id_val = obj.remove("id").unwrap();
    obj.insert("task_id".to_owned(), id_val);
    let renamed_reply = synthetic_reply(
        StatusCode::CREATED,
        "application/json",
        serde_json::to_vec(&renamed).unwrap(),
    );
    assert_rejected(
        CONTRACT.validate_response("createTask", &renamed_reply, true),
        "\"id\" is a required property",
    );

    // 4. Invalid `format: date-time`.
    let mut bad_date = valid_task.clone();
    bad_date["created_at"] = json!("not-a-timestamp");
    let bad_date_reply = synthetic_reply(
        StatusCode::CREATED,
        "application/json",
        serde_json::to_vec(&bad_date).unwrap(),
    );
    assert_rejected(
        CONTRACT.validate_response("createTask", &bad_date_reply, true),
        "is not a \"date-time\"",
    );
}

#[test]
fn validator_rejects_bad_headers_content_type_and_problem_violations() {
    let ok = synthetic_reply(
        StatusCode::CREATED,
        "application/json",
        serde_json::to_vec(&sample_valid_task()).unwrap(),
    );

    // 5. Missing mandatory version header (`Muster-API-Version`).
    let mut missing_hdr = ok.clone();
    missing_hdr.headers.remove("muster-api-version");
    assert_rejected(
        CONTRACT.validate_response("createTask", &missing_hdr, true),
        "missing required declared header Muster-API-Version",
    );

    // 6. Non-integer `Muster-API-Version` header.
    let mut bad_hdr = ok.clone();
    bad_hdr
        .headers
        .insert("muster-api-version", "v1".parse().unwrap());
    assert_rejected(
        CONTRACT.validate_response("createTask", &bad_hdr, true),
        "is not a base-10 integer",
    );

    // 7. Wrong Content-Type (`text/plain` on error instead of `application/problem+json`).
    let plain_err = synthetic_reply(StatusCode::NOT_FOUND, "text/plain", b"not found".to_vec());
    assert_rejected(
        CONTRACT.validate_response("showTask", &plain_err, true),
        "Content-Type \"text/plain\" not declared",
    );

    // 8. Non-empty body on 204 (`unlinkTask`).
    let non_empty_204 = synthetic_reply(StatusCode::NO_CONTENT, "application/json", b"{}".to_vec());
    assert_rejected(
        CONTRACT.validate_response("unlinkTask", &non_empty_204, true),
        "spec declares no content",
    );

    // 9. Busy (code 5) missing `Retry-After`.
    let busy_no_retry = synthetic_reply(
        StatusCode::SERVICE_UNAVAILABLE,
        "application/problem+json",
        serde_json::to_vec(&json!({
            "type": "https://muster.local/errors/busy",
            "title": "Busy, retry later",
            "status": 503,
            "detail": "busy",
            "code": 5
        }))
        .unwrap(),
    );
    assert_rejected(
        CONTRACT.validate_response("createTask", &busy_no_retry, true),
        "must include Retry-After",
    );
}

fn synthetic_reply(status: StatusCode, content_type: &str, bytes: Vec<u8>) -> Reply {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, content_type.parse().unwrap());
    headers.insert("muster-api-version", "1".parse().unwrap());
    headers.insert("muster-min-cli-version", "0.1.0".parse().unwrap());
    headers.insert("muster-schema-version", "1".parse().unwrap());
    Reply {
        status,
        headers,
        bytes,
    }
}

/// Asserts that the validator refused `result`, and for the reason `needle` names, so a
/// negative case can't pass on an unrelated failure (rust-style rule 17).
#[track_caller]
fn assert_rejected(result: Result<(), String>, needle: &str) {
    match result {
        Ok(()) => panic!("expected a rejection mentioning {needle:?}, but it validated"),
        Err(err) => assert!(
            err.contains(needle),
            "rejected, but not for {needle:?}: {err}"
        ),
    }
}

/// The validator follows `$ref`s into `components` and through array items, and applies
/// closed schemas and `type` arrays with `null` as JSON Schema 2020-12 says, so the live
/// cases can't pass because a keyword was skipped.
#[test]
fn validator_resolves_refs_and_applies_closed_and_nullable_schemas() {
    // createTask's 201 schema is only a `$ref`: a rejection of a TaskView field proves
    // the reference was followed.
    assert_eq!(
        CONTRACT
            .doc
            .pointer("/paths/~1v1~1tasks/post/responses/201/content/application~1json/schema/$ref"),
        Some(&json!("#/components/schemas/CreatedTaskView"))
    );
    // The similar tasks it may name have a schema of their own.
    let created = |similar: Value| {
        let mut task = sample_valid_task();
        task["similar"] = similar;
        CONTRACT.validate_response(
            "createTask",
            &synthetic_reply(
                StatusCode::CREATED,
                "application/json",
                serde_json::to_vec(&task).unwrap(),
            ),
            true,
        )
    };
    let named = json!({"id": "uwb-9", "title": "Fix it", "status": "closed", "outcome": "done"});
    created(json!([named])).unwrap();
    assert_rejected(
        created(json!([{"id": "uwb-9", "status": "open"}])),
        "\"title\" is a required property",
    );
    let mut wrong_type = sample_valid_task();
    wrong_type["priority"] = json!("high");
    assert_rejected(
        CONTRACT.validate_response(
            "createTask",
            &synthetic_reply(
                StatusCode::CREATED,
                "application/json",
                serde_json::to_vec(&wrong_type).unwrap(),
            ),
            true,
        ),
        "\"high\" is not of type \"integer\"",
    );
    let mut null_title = sample_valid_task();
    null_title["title"] = Value::Null;
    assert_rejected(
        CONTRACT.validate_response(
            "createTask",
            &synthetic_reply(
                StatusCode::CREATED,
                "application/json",
                serde_json::to_vec(&null_title).unwrap(),
            ),
            true,
        ),
        "null is not of type \"string\"",
    );

    // Through `items`: a TaskList whose task has a string priority.
    let list = json!({"tasks": [wrong_type]});
    assert_rejected(
        CONTRACT.validate_response(
            "listTasks",
            &synthetic_reply(
                StatusCode::OK,
                "application/json",
                serde_json::to_vec(&list).unwrap(),
            ),
            true,
        ),
        "\"high\" is not of type \"integer\"",
    );

    // Closed request bodies refuse an undeclared field; `type: [string, "null"]` takes
    // null but not a number.
    let typo = json!({"project": "uwb", "title": "t", "titel": "typo"});
    assert_rejected(
        CONTRACT.validate_request_body("createTask", "application/json", &typo),
        "Additional properties are not allowed",
    );
    CONTRACT
        .validate_request_body(
            "closeTask",
            "application/json",
            &json!({"outcome": "done", "token": null}),
        )
        .unwrap();
    assert_rejected(
        CONTRACT.validate_request_body(
            "closeTask",
            "application/json",
            &json!({"outcome": "done", "token": 5}),
        ),
        "5 is not of type",
    );
}

/// A stream item off its schema fails: inside the SSE `contentSchema` (`StreamItem` →
/// `HistoryView` → `ActorView`, a `oneOf` of closed objects) and on an NDJSON line.
#[test]
fn validator_rejects_stream_items_off_their_schema() {
    let item = |actor: Value, at: Value| {
        json!({
            "cursor": "00000000000000010000",
            "entry": {"id": "e1", "task": "uwb-1", "actor": actor, "verb": "created", "at": at}
        })
    };
    let sse = |data: Value| {
        synthetic_reply(
            StatusCode::OK,
            "text/event-stream",
            format!("id: e1\ndata: {data}\n\n").into_bytes(),
        )
    };
    let at = json!("2026-11-24T00:00:00Z");
    CONTRACT
        .validate_response(
            "streamEvents",
            &sse(item(json!({"agent": "mac:w1"}), at.clone())),
            true,
        )
        .unwrap();
    assert_rejected(
        CONTRACT.validate_response(
            "streamEvents",
            &sse(item(json!({"agent": "mac:w1", "extra": 1}), at)),
            true,
        ),
        "data contentSchema: schema validation failed",
    );
    assert_rejected(
        CONTRACT.validate_response(
            "streamEvents",
            &sse(item(json!({"agent": "mac:w1"}), json!(5))),
            true,
        ),
        "5 is not of type \"string\"",
    );
    let mut task_line = sample_valid_task();
    task_line["record"] = json!("task");
    CONTRACT
        .validate_response(
            "exportTasks",
            &synthetic_reply(
                StatusCode::OK,
                "application/x-ndjson",
                format!("{task_line}\n").into_bytes(),
            ),
            true,
        )
        .unwrap();
    task_line["priority"] = json!("high");
    assert_rejected(
        CONTRACT.validate_response(
            "exportTasks",
            &synthetic_reply(
                StatusCode::OK,
                "application/x-ndjson",
                format!("{task_line}\n").into_bytes(),
            ),
            true,
        ),
        "NDJSON line 1: schema validation failed",
    );
}

// ---- Success Cases for Planned Operations ------------------------------------------

#[tokio::test]
async fn doctor_returns_200_doctor_report() {
    let srv = LiveServer::start().await;
    srv.check("doctor", Req::get("/v1/doctor"), StatusCode::OK, None)
        .await;
}

// R4 turns this case on when it builds the event feed endpoint.
#[tokio::test]
#[ignore = "not built yet (roadmap R4)"]
async fn list_events_returns_200_event_page() {
    let srv = LiveServer::start().await;
    srv.check("listEvents", Req::get("/v1/events"), StatusCode::OK, None)
        .await;
}

#[tokio::test]
async fn export_tasks_returns_200_ndjson() {
    let srv = LiveServer::start().await;
    // Empty database returns 200 OK with empty NDJSON body.
    let empty = srv
        .check("exportTasks", Req::get("/v1/export"), StatusCode::OK, None)
        .await;
    assert_eq!(empty.bytes.as_slice(), b"");

    // Seed a project, two tasks (one claimed), a link and a note, then validate every line.
    srv.check(
        "addProject",
        Req::post("/v1/projects")
            .key(srv.fresh_key())
            .json(&json!({"key": "uwb", "name": "UWB"})),
        StatusCode::CREATED,
        None,
    )
    .await;
    let first = srv
        .check(
            "createTask",
            Req::post("/v1/tasks")
                .key(srv.fresh_key())
                .json(&json!({"project": "uwb", "title": "First"})),
            StatusCode::CREATED,
            None,
        )
        .await
        .json();
    let second = srv
        .check(
            "createTask",
            Req::post("/v1/tasks")
                .key(srv.fresh_key())
                .json(&json!({"project": "uwb", "title": "Second"})),
            StatusCode::CREATED,
            None,
        )
        .await
        .json();
    let a = first["id"].as_str().unwrap();
    let b = second["id"].as_str().unwrap();
    let claimed = srv
        .check(
            "claimTask",
            Req::post(format!("/v1/tasks/{a}/claim"))
                .key(srv.fresh_key())
                .json(&json!({})),
            StatusCode::OK,
            None,
        )
        .await
        .json();
    let token = claimed["token"].as_str().unwrap();
    srv.check(
        "linkTask",
        Req::post(format!("/v1/tasks/{a}/links"))
            .key(srv.fresh_key())
            .json(&json!({"kind": "blocks", "to": b})),
        StatusCode::CREATED,
        None,
    )
    .await;
    srv.check(
        "addNote",
        Req::post(format!("/v1/tasks/{a}/notes"))
            .key(srv.fresh_key())
            .json(&json!({"kind": "progress", "body": "halfway"})),
        StatusCode::CREATED,
        None,
    )
    .await;

    let exported = srv
        .check("exportTasks", Req::get("/v1/export"), StatusCode::OK, None)
        .await;
    let text = exported.text();
    assert!(!text.contains(token), "claim token leaked in /v1/export");
    assert_eq!(text.lines().count(), 5, "{text}");
}

#[tokio::test]
async fn import_tasks_returns_200_import_report() {
    let srv = LiveServer::start().await;
    srv.check(
        "importTasks",
        Req::post("/v1/import")
            .key(srv.fresh_key())
            .header("content-type", "application/x-ndjson")
            .raw(b"".to_vec()),
        StatusCode::OK,
        None,
    )
    .await;
}

/// `?procedures=true` and `?project=` are the document's, and so is a `procedure` line, and the
/// run and the decisions of a task's.
#[tokio::test]
async fn export_tasks_with_procedures_returns_lines_of_the_document() {
    let srv = LiveServer::start().await;
    let at = "2026-12-13T00:00:00Z";
    let lines = [
        json!({"record": "project", "key": "uwb", "name": "UWB", "repos": [], "next_number": 2,
               "created_at": at}),
        json!({"record": "procedure", "project": "uwb", "name": "pr", "version": 1,
               "defined_by": "mac:orch", "defined_at": at, "definition": {
                   "name": "pr", "start": {"evidence": {"issue": "int"}}, "step": [
                       {"name": "build", "kind": "work", "evidence": {"head": "sha"},
                        "next": "ci"},
                       {"name": "ci", "kind": "check", "by": "not_author",
                        "checks": ["deny", "check"], "next": "audit"},
                       {"name": "audit", "kind": "task",
                        "task": {"title": "Audit", "body": "", "exclude": "authors"}}]}}),
        json!({"record": "task", "schema": "muster.task/1", "id": "uwb-1", "title": "Follows",
               "body": "", "kind": "task", "priority": 2, "status": "open", "labels": [],
               "acceptance": [], "files": [], "claim_epoch": 0, "rev": 1, "created_at": at,
               "updated_at": at,
               "procedure": {"name": "pr", "version": 1, "step": "build", "since": at,
                             "round": 1, "rounds": {"build": 1}, "heads": [],
                             "start": {"issue": 545}, "evidence": {}, "authors": ["mac:w"],
                             "breaches": 0, "ended": "detached"},
               "decisions": [{"n": 1, "question": "Which?", "options": ["a"], "to": "person",
                              "by": "mac:w", "at": at}]}),
    ];
    let lines: Vec<String> = lines.iter().map(ToString::to_string).collect();
    srv.check(
        "importTasks",
        Req::post("/v1/import")
            .key(srv.fresh_key())
            .header("content-type", "application/x-ndjson")
            .raw(lines.join("\n").into_bytes()),
        StatusCode::OK,
        None,
    )
    .await;
    for (query, count) in [("?procedures=true&project=uwb", 3), ("?project=uwb", 2)] {
        let export = Req::get(format!("/v1/export{query}"));
        let exported = srv.check("exportTasks", export, StatusCode::OK, None).await;
        assert_eq!(exported.text().lines().count(), count, "{query}");
    }
    // A step's checks went in with the import and come out again, in their order.
    let export = Req::get("/v1/export?procedures=true&project=uwb");
    let exported = srv.check("exportTasks", export, StatusCode::OK, None).await;
    let text = exported.text();
    let line: Value = serde_json::from_str(text.lines().nth(1).unwrap()).unwrap();
    assert_eq!(
        line["definition"]["step"][1]["checks"],
        json!(["deny", "check"])
    );
}

#[tokio::test]
async fn list_inbox_returns_200_inbox_page() {
    let srv = LiveServer::start().await;
    srv.check("listInbox", Req::get("/v1/inbox"), StatusCode::OK, None)
        .await;
}

#[tokio::test]
async fn mark_inbox_read_returns_200_inbox_position() {
    let srv = LiveServer::start().await;
    srv.check(
        "markInboxRead",
        Req::post("/v1/inbox/read")
            .key(srv.fresh_key())
            .json(&json!({"through": 0})),
        StatusCode::OK,
        None,
    )
    .await;
}

#[tokio::test]
async fn list_agents_returns_200_agent_list() {
    let srv = LiveServer::start().await;
    srv.check("listAgents", Req::get("/v1/agents"), StatusCode::OK, None)
        .await;
}

#[tokio::test]
async fn list_subscriptions_returns_200_subscription_list() {
    let srv = LiveServer::start().await;
    srv.check(
        "listSubscriptions",
        Req::get("/v1/subscriptions"),
        StatusCode::OK,
        None,
    )
    .await;
}

#[tokio::test]
async fn set_push_if_unset_keeps_the_target_in_force() {
    let srv = LiveServer::start().await;
    let set = |body: serde_json::Value| {
        Req::post("/v1/push")
            .key(srv.fresh_key())
            .agent("mac:orch")
            .json(&body)
    };
    let first = srv
        .check(
            "setPush",
            set(json!({"target": "rex", "if_unset": true})),
            StatusCode::OK,
            None,
        )
        .await;
    assert_eq!(first.json(), json!({"target": "rex"}));
    let kept = srv
        .check(
            "setPush",
            set(json!({"target": "webhook:nowhere", "if_unset": true})),
            StatusCode::UNPROCESSABLE_ENTITY,
            None,
        )
        .await;
    assert_eq!(kept.json()["code"], 1);
    let shown = srv
        .check(
            "getPush",
            Req::get("/v1/push").agent("mac:orch"),
            StatusCode::OK,
            None,
        )
        .await;
    assert_eq!(shown.json(), json!({"target": "rex"}));
}

#[tokio::test]
async fn get_push_returns_200_push_view() {
    let srv = LiveServer::start().await;
    srv.check("getPush", Req::get("/v1/push"), StatusCode::OK, None)
        .await;
}

#[tokio::test]
async fn set_and_clear_push_return_200_push_view_and_204() {
    let srv = LiveServer::start().await;
    srv.check(
        "setPush",
        Req::post("/v1/push")
            .key(srv.fresh_key())
            .json(&json!({"target": "rex"})),
        StatusCode::OK,
        None,
    )
    .await;
    srv.check(
        "clearPush",
        Req::delete("/v1/push").key(srv.fresh_key()),
        StatusCode::NO_CONTENT,
        None,
    )
    .await;
}

/// A roadmap read before there is one, started, changed in every way with a dry run first, and
/// read whole and in part.
async fn check_roadmap(srv: &LiveServer, project: &str, rec: &mut CoverageRecorder) {
    let path = format!("/v1/projects/{project}/roadmap");
    let get = |query: &str| Req::get(format!("{path}{query}"));
    srv.check(
        "getRoadmap",
        get("").no_token(),
        StatusCode::UNAUTHORIZED,
        Some(rec),
    )
    .await;
    srv.check("getRoadmap", get(""), StatusCode::OK, Some(rec))
        .await;
    let change = |body: &Value| Req::post(&path).key(srv.fresh_key()).json(body);
    let root = json!({"reason": "start", "changes": [
        {"change": "root", "title": "The plan", "adopt_all": true}
    ]});
    srv.check(
        "changeRoadmap",
        change(&root).no_token(),
        StatusCode::UNAUTHORIZED,
        Some(rec),
    )
    .await;
    srv.check("changeRoadmap", change(&root), StatusCode::OK, Some(rec))
        .await;
    let mut made = Vec::new();
    for (title, kind) in [("Phase", "epic"), ("One", "task"), ("Two", "task")] {
        let body = json!({"project": project, "title": title, "kind": kind});
        let req = Req::post("/v1/tasks").key(srv.fresh_key()).json(&body);
        let made_one = srv
            .check("createTask", req, StatusCode::CREATED, None)
            .await;
        made.push(made_one.json()["id"].as_str().unwrap().to_owned());
    }
    let read = srv.check("getRoadmap", get(""), StatusCode::OK, Some(rec));
    let top = read.await.json()["root"]["id"].as_str().unwrap().to_owned();
    let (phase, one, two) = (&made[0], &made[1], &made[2]);
    for (dry_run, status) in [(true, StatusCode::OK), (false, StatusCode::OK)] {
        let body = json!({"reason": "split it", "dry_run": dry_run, "changes": [
            {"change": "root", "epic": top, "adopt": [phase]},
            {"change": "place", "task": one, "under": phase},
            {"change": "replace", "old": [one], "with": [two]}
        ]});
        srv.check("changeRoadmap", change(&body), status, Some(rec))
            .await;
    }
    for query in [
        "?closed=true".to_owned(),
        "?summary=true".to_owned(),
        format!("?under={phase}"),
    ] {
        srv.check("getRoadmap", get(&query), StatusCode::OK, Some(rec))
            .await;
    }
    let shown = Req::get(format!("/v1/tasks/{two}"));
    let shown = srv
        .check("showTask", shown, StatusCode::OK, Some(rec))
        .await;
    assert_eq!(shown.json()["place"]["path"][0]["id"], json!(phase));
    // Another project's plan, a task that isn't there, and a request that asks for nothing.
    let away = json!({"reason": "out", "changes": [
        {"change": "place", "task": format!("{project}-99999"), "out": true}
    ]});
    srv.check(
        "changeRoadmap",
        change(&away),
        StatusCode::NOT_FOUND,
        Some(rec),
    )
    .await;
    let nothing = json!({"reason": "out", "changes": []});
    srv.check(
        "changeRoadmap",
        change(&nothing),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(rec),
    )
    .await;
}

#[tokio::test]
async fn graph_task_returns_200_graph() {
    let srv = LiveServer::start().await;
    srv.check(
        "addProject",
        Req::post("/v1/projects")
            .key(srv.fresh_key())
            .json(&json!({"key": "uwb", "name": "UWB"})),
        StatusCode::CREATED,
        None,
    )
    .await;
    let task = srv
        .check(
            "createTask",
            Req::post("/v1/tasks")
                .key(srv.fresh_key())
                .json(&json!({"project": "uwb", "title": "Root"})),
            StatusCode::CREATED,
            None,
        )
        .await
        .json();
    let id = task["id"].as_str().unwrap();
    srv.check(
        "graphTask",
        Req::get(format!("/v1/tasks/{id}/graph")),
        StatusCode::OK,
        None,
    )
    .await;
}

#[tokio::test]
async fn graph_project_returns_200_with_every_kind_of_field() {
    let srv = LiveServer::start().await;
    let post = async |op: &str, path: &str, body: Value| {
        let status = if op == "blockTask" {
            StatusCode::OK
        } else {
            StatusCode::CREATED
        };
        let req = Req::post(path).key(srv.fresh_key()).json(&body);
        srv.check(op, req, status, None).await.json()
    };
    post(
        "addProject",
        "/v1/projects",
        json!({"key": "uwb", "name": "UWB"}),
    )
    .await;
    let epic = json!({"project": "uwb", "title": "Epic", "kind": "epic"});
    post("createTask", "/v1/tasks", epic).await;
    let first = json!({"project": "uwb", "title": "First", "parent": "uwb-1"});
    post("createTask", "/v1/tasks", first).await;
    let second = json!({"project": "uwb", "title": "Second"});
    post("createTask", "/v1/tasks", second).await;
    let link = json!({"kind": "blocks", "to": "uwb-3"});
    post("linkTask", "/v1/tasks/uwb-2/links", link).await;
    let block = json!({"on": "person", "reason": "which one?"});
    post("blockTask", "/v1/tasks/uwb-2/block", block).await;
    let graph = srv
        .check(
            "graphProject",
            Req::get("/v1/projects/uwb/graph?frontier=on_person&frontier=ready&hops=1"),
            StatusCode::OK,
            None,
        )
        .await
        .json();
    assert_eq!(graph["project"], "uwb");
    assert_eq!(
        graph["tasks"][0]["subtasks"],
        json!({"closed": 0, "total": 1})
    );
    assert_eq!(graph["tasks"][1]["display"], "on_person");
    assert_eq!(graph["tasks"][1]["downstream_open"], 1);
    assert_eq!(graph["tasks"][2]["display"], "waiting");
}

/// The stream sends a change made while it is open, its SSE `id` the item's cursor; resumed
/// from that cursor (`Last-Event-ID`), it doesn't send that event again.
#[tokio::test]
async fn stream_events_returns_200_sse() {
    let srv = LiveServer::start().await;
    srv.check(
        "addProject",
        Req::post("/v1/projects")
            .key(srv.fresh_key())
            .json(&json!({"key": "uwb", "name": "UWB"})),
        StatusCode::CREATED,
        None,
    )
    .await;
    srv.check(
        "createTask",
        Req::post("/v1/tasks")
            .key(srv.fresh_key())
            .json(&json!({"project": "uwb", "title": "Streamed"})),
        StatusCode::CREATED,
        None,
    )
    .await;
    let mut rec = CoverageRecorder {
        seen: BTreeMap::new(),
    };
    let first = srv
        .check_stream(
            "streamEvents",
            Req::get("/v1/stream").header("last-event-id", "0.0"),
            true,
            &mut rec,
        )
        .await;
    let text = first.text();
    let id = text
        .lines()
        .find_map(|l| l.strip_prefix("id: "))
        .unwrap_or_else(|| panic!("{text}"))
        .to_owned();
    assert!(text.contains("\"verb\":\"created\""), "{text}");
    let resumed = srv
        .check_stream(
            "streamEvents",
            Req::get("/v1/stream").header("last-event-id", id.as_str()),
            false,
            &mut rec,
        )
        .await;
    assert!(
        !resumed.text().lines().any(|l| l == format!("id: {id}")),
        "{}",
        resumed.text()
    );
    // A Last-Event-ID that isn't a cursor is bad input.
    srv.check(
        "streamEvents",
        Req::get("/v1/stream").header("last-event-id", "e123"),
        StatusCode::UNPROCESSABLE_ENTITY,
        None,
    )
    .await;
}
