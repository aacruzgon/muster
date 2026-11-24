//! Code several commands use, so that it has one home instead of living in one
//! command's module and being called from its siblings:
//!
//! - **output formatting:** the text form of a task, a task list, a claim or a
//!   problem, and the `--json` document a command prints on stdout;
//! - **the repo-mapping lookup:** the current repository's project, by its `origin`
//!   remote, then its path on this machine, which [`super::Context::project`] takes as
//!   its `mapped` step (docs/cli-and-api.md, "Commands");
//! - **the 60 s project cache:** the project list kept for 60 seconds, so that the
//!   lookup doesn't ask `musterd` on every command (requirement F1).
//!
//! Empty until C2 builds the commands (docs/roadmap.md). C2 and the later command
//! tasks add to this file instead of editing `mod.rs`.
