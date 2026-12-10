//! Stand-in programs: scripts a test writes and runs.

use std::path::Path;
use std::process::Command;

/// Writes `contents` to `path` as an executable file that a test can run at once.
///
/// `sh` writes the file, not this process. Linux refuses to run a file that any process holds
/// open for writing ("text file busy"), and a test on another thread that starts a program
/// copies this process's file descriptors into its child, which keeps them until it execs. So
/// a file written with [`std::fs::write`] can still be open for writing after that call has
/// returned. Renaming it into place doesn't help: the descriptor holds the file, whatever its
/// name. A descriptor this process never opens can't be copied.
///
/// # Panics
///
/// If `/bin/sh` can't be run or can't write the file.
pub fn write_executable(path: &Path, contents: &str) {
    let status = Command::new("/bin/sh")
        // `$0` is the path and `$1` the contents, so neither is read as shell syntax.
        .args(["-c", r#"printf %s "$1" > "$0" && chmod 755 "$0""#])
        .arg(path)
        .arg(contents)
        .status()
        .expect("run /bin/sh");
    assert!(
        status.success(),
        "couldn't write {}: {status}",
        path.display()
    );
}
