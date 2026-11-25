# Versioning and migrations

Three versions move independently: the SurrealDB version, the schema version and the API version. Each is pinned, recorded, and reported by `muster doctor`, and each changes only through a deliberate step. Then an upgrade of one never surprises the others.

| Version | Pinned in | Changes when | Who's affected |
| --- | --- | --- | --- |
| SurrealDB server, e.g. 4.0.1 | the deploy config and the systemd unit's binary path | you choose to upgrade | the `muster-store` crate only (N8) |
| `surrealdb` Rust SDK | `muster-store/Cargo.toml`, an exact version matching the server's major version | together with the server | `muster-store` only |
| Schema, e.g. 7 | the `schema_migration` table | a migration ships | `musterd`; never clients |
| API, e.g. v1 | the URL prefix and every response | a breaking change ships, which should be rare | the CLI, `rex-agent`, scripts |

## Upgrading SurrealDB

1. Read the release notes for breaking changes and upgrade notes. 4.0.1's note about approximate vector searches is an example.
2. Run the full test suite against the candidate version. The nightly suite on the PC runs every test on the pinned version and on the newest release ([Testing](testing.md)), so you learn early.
3. Take a fresh export and check it with `musterd admin restore-test`.
4. Stop `musterd`. Install the new binary beside the old one at `/opt/muster/surreal-<new>`, point the unit at it, and start it.
5. Start `musterd`, then run `muster doctor` and the smoke tests, which go through it.
6. To roll back, point the unit at the old binary. If the new version converted the data in a way the old one can't read, restore the export from step 3.

A major version whose data conversion is one-way, as 3.x to 4.0 was, goes through export and import into a fresh 4.x data directory, never an in-place conversion. The old directory stays untouched until the new one has run for a week.

## Schema migrations

- Migrations are numbered SurrealQL files: `schema/migrations/0001_init.surql`, `0002_subscriptions.surql`, and so on. `musterd admin migrate` applies the missing ones in order and records each in `schema_migration`.
- **`musterd` is stopped while a migration runs.** `cargo xtask deploy` stops it, migrates, starts the new binary and waits for `/readyz` ([Operations](operations.md#install-and-update)). `musterd admin migrate` enforces it: it refuses to run while `musterd`'s admin socket answers ([CLI and API](cli-and-api.md#administration)). A `DEFINE INDEX` run as a request of its own commits before its build and holds no writers, but a `DEFINE INDEX OVERWRITE` that replaces an index, or a build inside `BEGIN`, holds other sessions' writes to the table for up to 60 seconds, and an old `musterd` would meanwhile write rows the new schema may refuse ([review Q5](reviews/surrealdb-docs.md#q5-migrations-while-musterd-is-running)). Agents see exit 6 for the outage, which their leases outlast. The new `musterd` checks the schema it finds against the one it expects before it serves, so a deploy whose migration didn't run, or didn't finish, doesn't start: it exits with status 78 and stays down ([Operations](operations.md#services-on-the-pc)).
- Every migration is safe to run twice: `DEFINE ... IF NOT EXISTS` (or `OVERWRITE`, for a definition a migration deliberately replaces), and for type changes a named migration, `ALTER FIELD <field> ON <table> TYPE <kind> [ASSERT ...] MIGRATE EXISTING ROWS AS <name> USING <expr> FALLBACK <value>`, which 4.0 records by name and completes in the background. Re-running a named migration does nothing; reusing its name with a different transform is an error. [Spike P0.6](spikes/p0-6.md) ran each rule below on 4.0.1:
  - **`FALLBACK` is required** whenever the transform can fail or its result might not pass the field's definition; 4.0.1 refuses the `ALTER` without it. Every type change writes one.
  - **An `ASSERT` that reads `$value` is restated** in the `ALTER`, with the new `TYPE`; 4.0.1 refuses the `ALTER` otherwise ("restate or drop it with the new TYPE").
  - **A field that an index reads** is migrated in three steps: remove the index in one request, run the `ALTER`, and define the index again in a **later** request. 4.0.1 refuses an `ALTER` on an indexed field, and refuses a `DEFINE INDEX` in the transaction that runs the migration. Written that way, the whole file re-runs cleanly; a bare re-run of the `ALTER` while the index exists is refused. On `task` that covers `project`, `status`, `priority`, `title` and `body` (P0.6 ran `priority`; the others are untested).
  - **`musterd admin migrate` waits for `guaranteed`,** not for row counts: after the `ALTER` returns, it polls `INFO FOR TABLE` until the field is listed in `guaranteed` and no `verification` entry is left. Reads return transformed values while the rewrite is still running, so counting rows can't show it has finished. Whether a `DEFINE INDEX` after a migration that changes indexed values must also wait is untested; the runner waits before it anyway.
  - **A `DEFINE INDEX` can commit and still report an error** (the wait for its pending updates stopped). Before retrying one, the runner checks `INFO FOR INDEX`; a `ready` index is done.
  - **A build that ends in `error` is a failed migration**, which the runner reports and stops on, never waiting for `ready`. For a `UNIQUE` index it matters most: while its build has failed, a write that adds a value to it is refused, so a failed rebuild of `event_task`, `blocks_pair`, `parent_pair`, `one_parent` or another `UNIQUE` index blocks those writes until the index is rebuilt or removed ([review N13](reviews/surrealdb-docs.md#notes)).
  - **A migration that changes the `words` analyzer rebuilds its indexes.** After `DEFINE ANALYZER OVERWRITE`, an unchanged `DEFINE INDEX OVERWRITE` no longer applies the new analyzer in 4.0, so the migration runs `REBUILD INDEX` on `task_title`, `task_body` and `note_text` ([review N12](reviews/surrealdb-docs.md#notes)).
  - **A new required field on a table with rows** needs `MIGRATE EXISTING ROWS` to say what the rows hold, or an `option<>` type: the database runs at 4.0's compatibility level, which refuses it otherwise.
- Migrations only go forward. Undoing one means restoring the export taken just before it, which `musterd admin migrate` takes automatically.
- The database is created at 4.0's compatibility level, so a schemaful table with records asks for a migration whenever a change might not fit them, and `STRICT`, so a migration that names a table it hasn't defined fails instead of creating one ([Data model](data-model.md)). Both are set by setup, as root, not by a migration.
- A migration also changes what `musterd`'s startup schema check expects: the expected definitions are regenerated with each new migration and ship in the binary, so a new schema and the binary that expects it always ship together.
- `0001_init.surql` uses `IF NOT EXISTS` throughout ([Data model](data-model.md)). No database ran the earlier sketch, so nothing needs `OVERWRITE` to repair a schemaless `note`, `relates_to` or `duplicates`; a later migration that changes a definition writes it out.

## CLI and server compatibility

- `/v1` only grows: new fields, commands and endpoints. Clients ignore fields they don't know.
  - **Answers are open.** No response view refuses a field it doesn't declare, and the document doesn't close their schemas (`additionalProperties: false`), so an older CLI reads a newer server's answer, and the answer still passes the older document. The one exception is an actor (`{"agent": ...}` or `{"system": ...}`), whose one field says which it is. Problem details are open too, as RFC 9457 allows extension members.
  - **Requests are closed.** A request body refuses a field it doesn't declare (exit 1), a `RepoView` inside one included, so a typo is never silently ignored. An import's lines are the exception: they are the export's views, read as views are. An optional field may be absent or `null`, which mean the same: `DeferBody`'s `"until": null` clears a deferral, as no `until` does.
  - **Some sets of values grow.** A response may carry a value added after the client was built in these sets, and only these: a task's status, kind and outcome, what a blocked task waits on, a link's kind, a note's kind, an event's verb, the part of `musterd` that acted (`SystemActor`), a subscription's notices, where a search matched, and a doctor check. A client reads such a value as unknown (`muster_api::Growing`), shows it by its name marked `(unknown)`, and passes it on unchanged in `--json`. A request takes only values the server knows. Adding a value to one of these sets is oasdiff's `response-property-enum-value-added`, which CI's oasdiff check must therefore allow (its levels are in `.github/oasdiff-levels.txt`).
  - **The others don't grow in `/v1`:** how a claim ended, whether a claim was fresh or took over an expired one, whether it was new or the caller's own, whether a renewal extended or revived it, a doctor check's level (which decides `muster doctor`'s exit), and a task document's shape (`muster.task/1`, which a parser checks). Nor do the forms of an actor or of a repository mapping: `musterd` doesn't show a kind of either that `/v1` has no form for. A new value or form in any of these is a breaking change.
- A breaking change gets a `/v2` served beside `/v1` for at least one release, while `rex-agent` and scripts move over.
- The server reports the oldest CLI version it supports (`Muster-Min-CLI-Version`), and an older CLI exits 7 with the command to update. `cargo xtask deploy` updates both machines at once, so this should only happen to a machine that was off during a deploy.
- JSON output carries its own shape version (`"schema": "muster.task/1"`), so an agent's parser can check what it got.
