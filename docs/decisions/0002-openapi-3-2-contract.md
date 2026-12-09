# 0002. The HTTP API is an OpenAPI 3.2 contract, generated from the Rust types

- **Status:** accepted
- **Date:** 2026-11-23

## Context

`musterd` serves one HTTP API, `/v1`, to the `muster` CLI, to `rex-agent` through the CLI, and later to anything else. [Versioning](../versioning.md) promises that `/v1` only grows. A promise that nothing checks erodes.

OpenAPI 3.2 (released 2025-09-19) can describe server-sent events per event (`itemSchema` under `text/event-stream`); 3.0 and 3.1 could not. `/v1/stream` is such a stream. [utoipa](https://github.com/juhaku/utoipa) 6.0.0 (2026-09-23) generates OpenAPI 3.2 from Rust types, including SSE, but only when asked: it writes 3.1.0 by default.

## Decision

- The API is described by `openapi.yaml`, an OpenAPI **3.2.0** document **generated** from the types in `crates/muster-api` with utoipa (code first), built with `OpenApiVersion::Version32`. It is committed; CI fails if it differs from what the code generates, or if it doesn't start with `openapi: 3.2.0`.
- CI runs [oasdiff](https://github.com/oasdiff/oasdiff) between the last released spec and the new one and fails on any breaking change under `/v1`. oasdiff reports an `itemSchema` added or removed, but its issue #1167 (open at v1.39.0) says it doesn't classify changes *inside* one, so a breaking change to a `/v1/stream` item would pass. Until #1167 is fixed, a snapshot test checks the stream item's schemas byte for byte (`crates/muster-api/tests/golden/stream-item.schema.json`).
- Errors are [RFC 9457](https://www.rfc-editor.org/rfc/rfc9457) problem details (`application/problem+json`) with two extensions: `code` (the CLI exit code) and `task`.
- Writes carry an `Idempotency-Key` header (IETF draft -09: a quoted Structured Field String), backed by the `request` table, which stores the first response and replays it ([Concurrency](../concurrency.md)).
- Health (`/healthz`, `/readyz`) and `/metrics` sit outside `/v1` and outside the contract.

## Consequences

- The Rust types are the single source; the YAML is an artifact, never edited by hand.
- Contract tests validate every response against the spec, besides snapshot tests ([Testing](../testing.md)).
- A breaking change needs a `/v2` served beside `/v1` for at least one release.
- utoipa becomes a dependency of `muster-api` only. Its upgrades are reviewed like SurrealDB's.

## Updates

- **2026-11-25** (roadmap D4): until the first release exists, CI's `oasdiff` compares the new document with `main`'s `openapi.yaml`, and from then on with the last release's. `xtask` depends on utoipa too, with its `yaml` feature, to build the document's paths around `muster-api`'s schemas and write it out.
