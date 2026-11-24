//! `muster`: the CLI (docs/cli-and-api.md). Administration is `musterd admin`, on the
//! PC: this binary never links SurrealDB. Everything lives in the library beside it.

use muster::config::Environment;

fn main() -> std::process::ExitCode {
    let code = muster::run(std::env::args_os(), &Environment::from_process());
    std::process::ExitCode::from(code.code())
}
