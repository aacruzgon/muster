//! Exit codes and output from `musterd`'s command-line parser.

use muster_testkit::sandbox::Sandbox;

const MUSTERD: &str = env!("CARGO_BIN_EXE_musterd");

#[test]
fn admin_parse_error_exits_with_bad_input() {
    let temp = tempfile::tempdir().unwrap();
    let sandbox = Sandbox::new(temp.path());
    let output = sandbox
        .command(MUSTERD)
        .args(["admin", "--not-a-flag"])
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unexpected argument '--not-a-flag'"),
        "{stderr}"
    );
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert_eq!(output.stdout.as_slice(), b"");
}

#[test]
fn help_and_version_exit_successfully() {
    let temp = tempfile::tempdir().unwrap();
    let sandbox = Sandbox::new(temp.path());
    for (args, expected) in [
        (&["--help"][..], "Usage: musterd"),
        (&["admin", "--help"][..], "Usage: musterd admin"),
        (
            &["--version"][..],
            concat!("musterd ", env!("CARGO_PKG_VERSION")),
        ),
    ] {
        let output = sandbox.command(MUSTERD).args(args).output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert!(stdout.contains(expected), "{args:?}: {stdout}");
        assert_eq!(output.stderr.as_slice(), b"", "{args:?}: {output:?}");
    }
}
