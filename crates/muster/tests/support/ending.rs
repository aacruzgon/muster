//! Ends the helpers a test's commands started. They are detached, so nothing else does until
//! they have been idle for 10 minutes.

use std::fs::{self, File};
use std::path::Path;
use std::time::Duration;

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

/// Ends the helper at `place`, its directory, and sees that no other stays: this process takes
/// the lock, and keeps it. A helper still starting finds it held, or finds no configuration,
/// since `config`, the configuration's directory, is removed.
pub(crate) fn end_helpers(place: &Path, config: &Path) {
    take(place);
    let _ = fs::remove_dir_all(config);
    // For one that had read the configuration by then, to come to the lock before the
    // directories go.
    std::thread::sleep(Duration::from_millis(50));
    take(place);
}

/// Kills whoever holds the lock until this process does. With no lock there is no helper.
fn take(place: &Path) {
    let path = place.join("helper.lock");
    while let Ok(lock) = File::options().read(true).write(true).open(&path) {
        if lock.try_lock().is_ok() {
            // Held until this process ends, under its own id.
            let _ = fs::write(&path, std::process::id().to_string());
            std::mem::forget(lock);
            return;
        }
        let holder = fs::read_to_string(&path)
            .ok()
            .and_then(|pid| pid.trim().parse().ok());
        if let Some(pid) = holder {
            if pid == i32::try_from(std::process::id()).unwrap() {
                return;
            }
            let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}
