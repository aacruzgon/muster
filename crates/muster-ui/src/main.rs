//! The `muster-ui` binary: everything is in the library.

fn main() -> std::process::ExitCode {
    match muster_ui::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("muster-ui: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}
