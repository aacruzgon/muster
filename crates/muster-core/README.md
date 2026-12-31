# muster-core

Muster's domain: identifiers, tasks, links, agents, events, and the rules that govern them (the lifecycle, readiness, lease renewal, procedures and the roadmap) as pure functions. No I/O and no clock: every rule takes `now` as a parameter. See `docs/` in the repository, starting at `docs/README.md`.

```rust
use muster_core::{Status, TaskId};

let id: TaskId = "uwb-17".parse().unwrap();
assert_eq!(id.to_string(), "uwb-17");
assert!(Status::InProgress.holds_claim());
assert!(!Status::Open.holds_claim());
```
