# muster-store

The `Store` trait: every read and write `musterd` makes, as narrow operations (`claim`, `ready`, `link`), not general queries. Each write is one transaction that applies a decision from `muster-core` and appends its event (docs/concurrency.md). `SurrealStore` is its SurrealDB implementation, and this crate is the only one that names the `surrealdb` crate (ADR 0001). The trait's documentation states the rules that implementation follows: conflicts classified by kind and retried whole, every statement checked, token sessions, no protected parameter names, no task deletes, and `ORDER BY id` wherever order matters.

```rust
use muster_store::{StoreError, Missing};
use muster_core::ExitCode;

let e = StoreError::NotFound(Missing::Task("uwb-17".parse().unwrap()));
assert_eq!(e.exit_code(), ExitCode::NotFound);
```
