# muster-api

The `/v1` HTTP API's types, shared by `musterd` and the `muster` CLI: every request body, query, response and view, the table of operations, and RFC 9457 problem details. The OpenAPI 3.2.0 document (`openapi.yaml`) is generated from these types with utoipa and committed (ADR 0002). No response but a granted claim carries a claim token.

```rust
use muster_api::{API_VERSION, OPENAPI_VERSION, Problem};
use muster_core::ExitCode;

assert_eq!(API_VERSION, 1);
assert_eq!(OPENAPI_VERSION, "3.2.0");
let p = Problem::new(ExitCode::AlreadyClaimed, "claimed by mac:w-build-3").unwrap();
assert_eq!(p.status(), 409);
assert!(Problem::new(ExitCode::Ok, "fine").is_err());
```
