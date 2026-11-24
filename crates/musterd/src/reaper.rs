//! The lease reaper (its decision is `muster_core::decide_expiry`) and the clock guard
//! (writes refused while the clock is behind the change feed, ADR 0004): task D3
//! (docs/roadmap.md). D3 fills this file, and edits only the startup wiring in `lib.rs` and
//! `main.rs`.
