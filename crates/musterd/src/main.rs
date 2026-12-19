//! The `musterd` binary: parses the command line and hands it to the library
//! (docs/roadmap.md, task D1).

use std::process::ExitCode;

use clap::{Parser, error::ErrorKind};
use muster_core::ExitCode as Exit;

fn main() -> ExitCode {
    match musterd::Cli::try_parse() {
        Ok(cli) => musterd::run(cli),
        Err(error) => {
            let _ = error.print();
            let code = match error.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => Exit::Ok,
                _ => Exit::BadInput,
            };
            ExitCode::from(code.code())
        }
    }
}
