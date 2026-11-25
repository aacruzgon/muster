//! Spike S7: search performance at N4's scale (docs/spikes/s7-search.md). The binary `s7`
//! runs each step; the test `tests/semantics.rs` checks the prototypes' matching and order.

pub mod bench;
pub mod checks;
pub mod corpus;
pub mod env;
pub mod load;
pub mod memindex;
pub mod queries;
pub mod search;
pub mod text;
pub mod writes;
