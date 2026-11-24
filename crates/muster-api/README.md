# muster-api

The `/v1` HTTP API's types, shared by `musterd` and the `muster` CLI. The OpenAPI 3.2 document (`openapi.yaml`) is generated from these types with utoipa and committed (ADR 0002). Errors are RFC 9457 problem details.

```rust
use muster_api::{Problem, API_VERSION};
use muster_core::ExitCode;

assert_eq!(API_VERSION, 1);
let p = Problem::new(ExitCode::AlreadyClaimed, "claimed by mac:w-build-3");
assert_eq!(p.status, 409);
```
