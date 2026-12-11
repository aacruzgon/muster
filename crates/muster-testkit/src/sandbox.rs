//! A sandbox for a test's `musterd`: a home, a runtime directory and state directories of its
//! own, so it can't reach the admin socket or lock of a `musterd` the same user runs (GitHub
//! #181).
//!
//! The runtime directory alone isn't enough. The direct admin commands also look for a server
//! in `/run/user/<uid>` and in `~/.local/run`, whatever `XDG_RUNTIME_DIR` says. A `musterd`
//! built for tests (its `test-env` feature) takes the first from the sandbox too, and refuses
//! to run if any of the three is outside it. So every test that runs the binary starts it with
//! [`Sandbox::command`], and one that doesn't, fails.

use std::ffi::OsStr;
use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The variable that names the sandbox to a `musterd` built for tests.
pub const ROOT_ENV: &str = "MUSTER_TEST_ROOT";

/// The directories of one test's `musterd`, all under one root.
#[derive(Debug, Clone)]
pub struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    /// A sandbox in `root`, a temporary directory of the test's own. Creates the home and
    /// the runtime directory in it.
    ///
    /// # Panics
    ///
    /// If `root` isn't absolute or the directories can't be created.
    pub fn new(root: &Path) -> Self {
        assert!(root.is_absolute(), "{} isn't absolute", root.display());
        let sandbox = Self {
            root: root.to_owned(),
        };
        for dir in [sandbox.home(), sandbox.runtime_dir()] {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)
                .unwrap_or_else(|e| panic!("couldn't create {}: {e}", dir.display()));
        }
        sandbox
    }

    /// `$HOME`.
    pub fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    /// `$XDG_RUNTIME_DIR`.
    pub fn runtime_dir(&self) -> PathBuf {
        self.root.join("run")
    }

    /// What stands for systemd's `/run/user/<uid>`. [`Sandbox::new`] doesn't create it: a
    /// test that wants a server found there does.
    pub fn user_runtime_dir(&self) -> PathBuf {
        self.root.join("user-run")
    }

    /// The admin socket of a `musterd` running in the sandbox.
    pub fn admin_socket(&self) -> PathBuf {
        self.runtime_dir().join("musterd/admin.sock")
    }

    /// The environment of a process in the sandbox, over the test's own. For a child that
    /// isn't started with [`Sandbox::command`].
    pub fn vars(&self) -> [(&'static str, PathBuf); 7] {
        let home = self.home();
        [
            (ROOT_ENV, self.root.clone()),
            ("XDG_RUNTIME_DIR", self.runtime_dir()),
            ("XDG_CONFIG_HOME", home.join(".config")),
            ("XDG_DATA_HOME", home.join(".local/share")),
            ("XDG_STATE_HOME", home.join(".local/state")),
            ("XDG_CACHE_HOME", home.join(".cache")),
            ("HOME", home),
        ]
    }

    /// `program` with the sandbox's environment, and without the credentials systemd may
    /// have given the test's own process.
    pub fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .envs(self.vars())
            .env_remove("CREDENTIALS_DIRECTORY");
        command
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_directory_of_a_command_is_in_the_sandbox() {
        let temp = tempfile::tempdir().unwrap();
        let sandbox = Sandbox::new(temp.path());
        assert!(sandbox.home().is_dir() && sandbox.runtime_dir().is_dir());
        assert!(!sandbox.user_runtime_dir().exists());
        let out = sandbox.command("/usr/bin/env").output().expect("run env");
        let env = String::from_utf8(out.stdout).unwrap();
        for (name, dir) in sandbox.vars() {
            assert!(dir.starts_with(temp.path()), "{name}={}", dir.display());
            let line = format!("{name}={}", dir.display());
            assert!(env.lines().any(|l| l == line), "{line} not in {env}");
        }
    }
}
