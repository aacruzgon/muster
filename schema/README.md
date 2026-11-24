# Schema migrations

The numbered SurrealQL files that make Muster's schema, applied in order by `musterd admin migrate` ([versioning](../docs/versioning.md#schema-migrations)). `muster-store` compiles them in (`muster_store::schema::MIGRATIONS`), and a test fails if a file here isn't listed there, in order, under its own name.

- **Names.** `NNNN_<what>.surql`, numbered from `0001` with no gap. The runner records each as `schema_migration:<n>` with its name, and refuses a database that records a number this binary doesn't carry (a newer `musterd` migrated it), a different name under a number, or a gap.
- **Safe to run twice.** Every `DEFINE` is `IF NOT EXISTS`, or `OVERWRITE` for a definition a migration deliberately replaces; a type change is a named `ALTER FIELD ... MIGRATE EXISTING ROWS AS <name> USING <expr> FALLBACK <value>`, which 4.0 runs once.
- **No namespace or database.** The connection that applies a file has already selected them (`muster`/`main` in production), and root creates them at setup ([security](../docs/security.md#surrealdb-credentials)).
- **Requests.** A file goes to the server as one request, outside any client-side transaction. A line that is exactly `-- muster: next request` ends one request and starts the next: 4.0.1 refuses a `DEFINE INDEX` in the request that runs a named migration, so a type change on an indexed field is written as `REMOVE INDEX`, the next-request line, the `ALTER`, the next-request line, and the `DEFINE INDEX` again.
- **Finished before the next request, and before recorded.** After each request the runner waits until no table lists an unfinished migration (`INFO FOR TABLE`'s `verification`, and every migrated field in `guaranteed`) and every index is `ready`: the next request then starts on finished rows, and the file is recorded only after its last request has finished. A failed statement stops the run before the record, so running `migrate` again resumes.

`0001_init.surql` is the [data model's schema sketch](../docs/data-model.md), statement for statement, without the sketch's first line (the namespace and database); a test compares the two.
