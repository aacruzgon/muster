//! Runs the real `muster` binary in a throwaway home with a valid configuration.

use std::process::Command;

/// A machine token.
const MACHINE_TOKEN: &str = "machine-token-0123456789abcdef";

/// What a run did.
#[derive(Debug)]
pub(crate) struct Run {
    /// The exit code.
    pub(crate) code: Option<i32>,
    /// Standard error.
    pub(crate) stderr: String,
}

impl Run {
    /// The command line was accepted and the settings were good: the command ran, and
    /// said it isn't built yet.
    pub(crate) fn built_yet(&self) -> bool {
        self.stderr.contains("isn't built yet")
    }
}

/// A config directory, and the binary run against it.
pub(crate) struct Muster {
    /// Holds the config directory for as long as the run does.
    pub(crate) dir: tempfile::TempDir,
}

impl Muster {
    /// A directory with a good `config.toml` and a token file of mode 600.
    pub(crate) fn configured() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("muster");
        std::fs::create_dir(&config).unwrap();
        std::fs::write(
            config.join("config.toml"),
            "server = \"http://127.0.0.1:1\"\nmachine = \"mac\"\n",
        )
        .unwrap();
        write_token(&config.join("token"), MACHINE_TOKEN, 0o600);
        Self { dir }
    }

    /// Runs `muster args` with `env` set, and every `MUSTER_*` variable of the test
    /// process's own removed.
    pub(crate) fn run(&self, args: &[&str], env: &[(&str, &str)]) -> Run {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_muster"));
        cmd.args(args)
            .env_clear()
            .env("XDG_CONFIG_HOME", self.dir.path())
            .env("HOME", self.dir.path());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        Run {
            code: out.status.code(),
            stderr: String::from_utf8(out.stderr).unwrap(),
        }
    }
}

/// Writes a token file with `mode`.
fn write_token(path: &std::path::Path, text: &str, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}
