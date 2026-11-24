# CLI and API

The CLI (`muster`) is a thin client of one versioned HTTP API (`/v1`) served by `musterd`. Agents, `rex-agent` and scripts all use the CLI. Nothing but `musterd` talks to SurrealDB, so a SurrealDB upgrade never changes what clients see.

## Commands

| Command | Does | Writes |
| --- | --- | --- |
| `muster ready [--project P] [--label L] [--limit N]` | Ready tasks, by priority then age | no |
| `muster show ID [--events] [--notes]` | One task with its links, claim, notes and history | no |
| `muster list [--status S] [--mine] [--label L]` | Filtered task list | no |
| `muster search TEXT` | Full-text search over titles, bodies and notes | no |
| `muster graph ID [--depth N]` | What blocks the task and what it blocks, as a tree | no |
| `muster create TITLE [--body -] [--kind K] [-p N] [--label L] [--blocks ID] [--parent ID]` | New task; `-` reads the body from stdin | yes |
| `muster edit ID [--title] [--body -] [-p N] [--label +L/-L]` | Change fields; refused while another agent holds the claim, unless `--force` | yes |
| `muster link A blocks\|parent-of\|relates-to\|duplicates B` / `unlink` | Add or remove an edge; refused if it would make a cycle | yes |
| `muster claim [ID] [--lease 15m]` | Claim the task, or the top ready task when no id is given; prints the claim token | yes |
| `muster renew ID --token T` | Extend the lease | yes |
| `muster release ID --token T [--note -]` | Give the task back to ready | yes |
| `muster close ID --token T [--outcome done] [--report -]` | Close with an outcome and the report | yes |
| `muster block ID --on person\|task\|external --reason TEXT` | Set blocked; a claim on the task is given up | yes |
| `muster reopen ID` / `defer ID --until DATE` | Back to open / hide from ready until a date | yes |
| `muster note ID [--kind progress\|finding\|question] -` | Attach a note | yes |
| `muster project add\|list\|map` | Manage projects and the repo-to-project mapping | yes |
| `muster import FILE.jsonl [--from beads]` / `export` | JSONL in and out | import only |
| `muster status` / `doctor` | Server reachability, versions, lease and backup health | no |

The project comes from `--project`, then the current repo's mapping, then `MUSTER_PROJECT`. A command that needs a project and finds none fails; it never guesses.

## Output and exit codes

Every command takes `--json` and prints one JSON document on stdout; errors go to stderr as the API's RFC 9457 problem object, for example `{"type": "https://muster.local/errors/already-claimed", "status": 409, "code": 3, "task": "uwb-17", "detail": "claimed by mac:w-build-3"}`. The JSON shapes are versioned with the API and covered by snapshot tests, because agents parse them.

| Exit | Meaning | Agent should |
| --- | --- | --- |
| 0 | Done | Carry on |
| 1 | Bad input or refused rule (cycle, bad status) | Fix the command |
| 2 | Not found | Check the id |
| 3 | Already claimed by someone else | Pick another task |
| 4 | Lease lost (expired or re-claimed) | Stop and report |
| 5 | Busy: a conflict outlasted the retries | Retry after a second |
| 6 | Server unreachable or timed out | Report; don't work around it |
| 7 | Version mismatch between CLI and server | Update the CLI |

## The HTTP API

The API is defined by an [OpenAPI 3.2](https://spec.openapis.org/oas/v3.2) document, `openapi.yaml`, generated from the Rust types in `muster-api`. That document is the contract. The CLI, tests and any later client are checked against it, so the server and its clients can't drift apart unnoticed.

- **Code first, committed.** The request and response types in `muster-api` derive their schemas with [utoipa](https://github.com/juhaku/utoipa) 6, which supports 3.2. `cargo xtask openapi` writes `openapi.yaml` into the repo, and CI fails if the committed file differs from what the code generates.
- **"`/v1` only grows", enforced.** CI runs [oasdiff](https://github.com/oasdiff/oasdiff) between the last release's spec and the new one, and fails on any breaking change under `/v1`: a removed field, a narrowed type, a new required parameter.
- **Responses are checked too.** The API contract tests ([Testing](testing.md)) validate every response body against its schema in the spec, besides the snapshot tests.
- **Resources.** `/projects`, `/tasks`, `/tasks/{id}/claim`, `/tasks/{id}/links`, `/tasks/{id}/notes`, `/events`. Each operation has an `operationId` that names the CLI command it serves, such as `claimTask`.
- **Errors** follow [RFC 9457](https://www.rfc-editor.org/rfc/rfc9457) problem details (`application/problem+json`): `type`, `title`, `status` and `detail`, plus `code` (the CLI's exit code) and `task`. The CLI prints the same object on stderr with `--json`.
- **Writes** take an `Idempotency-Key` header (the `request_id` in [Concurrency](concurrency.md)), following the IETF draft for that header. A repeated key returns the first answer.
- **Auth** is a bearer security scheme (the machine token), declared once in the spec and required on every operation except the health checks.
- **`GET /v1/stream`** is a server-sent event stream of task changes. OpenAPI 3.2 can describe each event's schema (`itemSchema` under `text/event-stream`), which 3.1 couldn't.
- **Health and metrics** are outside `/v1` and outside the contract: `GET /healthz`, `GET /readyz`, and `GET /metrics` for Prometheus ([Operations](operations.md)).
- **Versions.** The API version and the schema version come back on every response (`Muster-API-Version`, `Muster-Schema-Version`). The CLI refuses a server with a newer major API version (exit 7).
- **The CLI's `--json` output reuses the spec's schemas.** `muster schema <name>` prints the JSON Schema of any output, so an agent or script can validate what it parses.
