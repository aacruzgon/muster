#![doc = include_str!("../README.md")]

// The modules are declared here, each an empty file, so the tasks that fill them never edit
// this one (docs/roadmap.md, "One owner per crate root").
pub mod history;
pub mod mem;
pub mod net;
pub mod procedure;
pub mod proxy;
pub mod sandbox;
pub mod script;
pub mod surreal;
