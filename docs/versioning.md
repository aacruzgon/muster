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
2. Run the full test suite against the candidate version. CI runs every test on the pinned version and on the newest release, so you learn early.
3. Take a fresh export and check it with `restore-test`.
4. Stop `musterd`. Install the new binary beside the old one at `/opt/muster/surreal-<new>`, point the unit at it, and start it.
5. Run `muster doctor` and the smoke tests, then start `musterd`.
6. To roll back, point the unit at the old binary. If the new version converted the data in a way the old one can't read, restore the export from step 3.

A major version whose data conversion is one-way, as 3.x to 4.0 was, goes through export and import into a fresh 4.x data directory, never an in-place conversion. The old directory stays untouched until the new one has run for a week.

## Schema migrations

- Migrations are numbered SurrealQL files: `schema/migrations/0001_init.surql`, `0002_subscriptions.surql`, and so on. `muster admin migrate` applies the missing ones in order and records each in `schema_migration`.
- Every migration is safe to run twice: `DEFINE ... IF NOT EXISTS` or `OVERWRITE`, and named `ALTER FIELD ... MIGRATE EXISTING ROWS` for type changes, which 4.0 records by name and completes in the background (`muster admin migrate` waits for it; how a re-run behaves is a Phase 0 check).
- Migrations only go forward. Undoing one means restoring the export taken just before it, which `muster admin migrate` takes automatically.
- The database is created at 4.0's compatibility level, so a schemaful table with records asks for a migration whenever a change might not fit them.

## CLI and server compatibility

- `/v1` only grows: new fields, commands and endpoints. Clients ignore fields they don't know.
- A breaking change gets a `/v2` served beside `/v1` for at least one release, while `rex-agent` and scripts move over.
- The server reports the oldest CLI version it supports, and an older CLI exits 7 with the command to update. `muster admin deploy` updates both machines at once, so this should only happen to a machine that was off during a deploy.
- JSON output carries its own shape version (`"schema": "muster.task/1"`), so an agent's parser can check what it got.
