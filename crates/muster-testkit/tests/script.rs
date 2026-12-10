//! The stand-in scripts a test writes can be run at once, while other threads start programs.

use std::process::Command;

use muster_testkit::script::write_executable;

#[test]
fn a_script_holds_exactly_what_was_given() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("it's a $script");
    let contents = "#!/bin/sh\nprintf '%s\\n' \"$1\" 'a \\ and a %s'\n";
    write_executable(&path, contents);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
    let out = Command::new(&path).arg("given").output().unwrap();
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "given\na \\ and a %s\n"
    );
}

/// With [`std::fs::write`] in place of [`write_executable`] this fails on Linux with "text
/// file busy": one thread's child still holds another's script open for writing.
#[test]
fn a_new_script_runs_while_other_threads_start_programs() {
    let dir = tempfile::tempdir().unwrap();
    std::thread::scope(|scope| {
        for thread in 0..8 {
            let dir = dir.path();
            scope.spawn(move || {
                for round in 0..50 {
                    let path = dir.join(format!("{thread}-{round}"));
                    write_executable(&path, "#!/bin/sh\n");
                    let status = Command::new(&path).status().unwrap();
                    assert!(status.success(), "{status}");
                }
            });
        }
    });
}
