//! The API contract tests (docs/testing.md): every command's `--json` output and exit
//! code, and every documented error's problem object, against golden files in
//! `tests/golden/`, with the real `muster` binary run against `musterd`'s real router over
//! `MemStore`.
//!
//! - `cases` is the goldens: one test per command and per documented error.
//! - `schemas` checks every golden against the schema `muster schema` prints, and that
//!   the check can fail.
//! - `coverage` fails when a command has no golden, or a golden no case.
//! - `follow_ups` is what C3 settled after C2's audit.
//! - `launcher` is `muster run`, which prints no document: its claim, exit mapping,
//!   renewal and signals.
//! - `procedures` is the procedure commands and `muster run`'s `work` step, over the real
//!   store on a throwaway SurrealDB, since `MemStore` keeps no runs.
//! - `report` is `muster report github`, over the real store and a stand-in `gh`.
//! - `requests` checks every request the cases send, and the export's lines, against
//!   `muster-api`'s document.
//! - `ending` ends the helpers the commands start in the build that uses them (`rig`).
//! - `token_fd` checks that every holder write gives with `--token-fd` what it gives with
//!   `--token`.

mod busy;
mod cases;
mod coverage;
#[path = "../support/ending.rs"]
mod ending;
mod follow_ups;
mod golden;
mod launcher;
mod procedures;
mod report;
mod requests;
mod rig;
mod schemas;
mod token_fd;
mod validate;
