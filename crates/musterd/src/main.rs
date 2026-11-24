//! The `musterd` binary: parses the command line and hands it to the library
//! (docs/roadmap.md, task D1).

use clap::Parser;

fn main() -> std::process::ExitCode {
    musterd::run(musterd::Cli::parse())
}
