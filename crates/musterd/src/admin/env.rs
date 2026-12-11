//! What an admin command takes from its surroundings, in one value, so tests give their own
//! instead of changing the process's environment.

use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

/// The environment variable naming the `surreal` binary the commands run, instead of the
/// pinned one under `/opt/muster` or the one on `PATH`.
pub(crate) const SURREAL_BIN_ENV: &str = "MUSTER_SURREAL_BIN";

/// Where the root password is: written at install, mode 600 and owned by root
/// (docs/operations.md, "Install and update").
pub(crate) const ROOT_PASSWORD_FILE: &str = "/etc/muster/root.pass";

/// The directory a test confines its `musterd` to (`muster_testkit::sandbox`). Only a build
/// with the `test-env` feature reads it, which this crate's tests turn on and a release never
/// has. Such a build looks for no admin socket or lock outside that directory.
const TEST_ROOT_ENV: &str = "MUSTER_TEST_ROOT";

/// The directory under [`TEST_ROOT_ENV`] that stands for systemd's `/run/user/<uid>`.
const TEST_USER_DIR: &str = "user-run";

/// The surroundings of an admin command.
#[derive(Debug, Clone)]
pub(crate) struct Env {
    /// Where the admin socket lives: absolute `$XDG_RUNTIME_DIR`, else on Linux
    /// `/run/user/<uid>` when it exists and is this user's, else `~/.local/run`.
    pub(crate) runtime_dir: Option<PathBuf>,
    /// The other candidates of the three, where a server started with other surroundings
    /// keeps its socket. The direct commands refuse while a server is at any of them.
    pub(crate) other_runtime_dirs: Vec<PathBuf>,
    /// `$HOME`.
    pub(crate) home: Option<PathBuf>,
    /// [`SURREAL_BIN_ENV`], when set and not empty.
    pub(crate) surreal_bin: Option<PathBuf>,
    /// The root user's password file, [`ROOT_PASSWORD_FILE`].
    pub(crate) root_password_file: PathBuf,
}

impl Env {
    /// The running process's surroundings.
    ///
    /// # Panics
    ///
    /// In a build with the `test-env` feature, when they reach outside the test's sandbox:
    /// a test that forgets it fails, instead of reaching the `musterd` its user runs.
    pub(crate) fn from_process() -> Self {
        let env = Self::from_vars(|name| std::env::var_os(name));
        if cfg!(feature = "test-env") {
            let root = std::env::var_os(TEST_ROOT_ENV).map(PathBuf::from);
            let user_dir = user_runtime_path(rustix::process::geteuid().as_raw());
            if let Err(reason) = env.sandboxed(root.as_deref(), &user_dir) {
                panic!(
                    "this musterd is built for tests (feature `test-env`) and runs only in \
                     a test's sandbox (muster_testkit::sandbox): {reason}"
                );
            }
        }
        env
    }

    /// The surroundings that `var` describes. An empty variable counts as unset, and so
    /// does a relative `XDG_RUNTIME_DIR`, which the XDG base directory specification says
    /// to ignore.
    pub(crate) fn from_vars(var: impl Fn(&str) -> Option<OsString>) -> Self {
        let user_dir = if cfg!(feature = "test-env") {
            // The sandbox's stand-in or nothing, never the real one.
            var(TEST_ROOT_ENV).and_then(|root| {
                let dir = PathBuf::from(root).join(TEST_USER_DIR);
                owned_directory(dir, rustix::process::geteuid().as_raw())
            })
        } else {
            user_runtime_dir()
        };
        Self::from_vars_and_user_dir(var, user_dir)
    }

    /// As [`Env::from_vars`], with `user_dir` as systemd's `/run/user/<uid>`.
    pub(crate) fn from_vars_and_user_dir(
        var: impl Fn(&str) -> Option<OsString>,
        user_dir: Option<PathBuf>,
    ) -> Self {
        let path = |name: &str| {
            var(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let home = path("HOME");
        let mut candidates: Vec<PathBuf> = Vec::new();
        for dir in [
            path("XDG_RUNTIME_DIR").filter(|dir| dir.is_absolute()),
            user_dir,
            home.as_deref()
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join(".local/run")),
        ]
        .into_iter()
        .flatten()
        {
            if !candidates.contains(&dir) {
                candidates.push(dir);
            }
        }
        let mut candidates = candidates.into_iter();
        Self {
            runtime_dir: candidates.next(),
            other_runtime_dirs: candidates.collect(),
            home,
            surreal_bin: path(SURREAL_BIN_ENV),
            root_password_file: PathBuf::from(ROOT_PASSWORD_FILE),
        }
    }

    /// Whether the home and every runtime directory are under `root`, and `root` doesn't
    /// hold `user_dir`, the real `/run/user/<uid>`. Otherwise why not.
    fn sandboxed(&self, root: Option<&Path>, user_dir: &Path) -> Result<(), String> {
        let Some(root) = root.filter(|root| root.is_absolute()) else {
            return Err(format!("{TEST_ROOT_ENV} must name an absolute directory"));
        };
        if user_dir.starts_with(root) {
            return Err(format!(
                "{TEST_ROOT_ENV}={} holds {}",
                root.display(),
                user_dir.display()
            ));
        }
        let dirs = self
            .home
            .iter()
            .chain(&self.runtime_dir)
            .chain(&self.other_runtime_dirs);
        for dir in dirs {
            if !dir.starts_with(root) || dir.components().any(|c| c == Component::ParentDir) {
                return Err(format!("{} is outside {}", dir.display(), root.display()));
            }
        }
        Ok(())
    }
}

/// systemd's runtime directory for this user, `/run/user/<uid>`, on Linux when it is a
/// directory this user owns: where a `musterd` under systemd keeps its admin socket.
fn user_runtime_dir() -> Option<PathBuf> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let uid = rustix::process::geteuid().as_raw();
    owned_directory(user_runtime_path(uid), uid)
}

/// Where systemd puts the runtime directory of the user `uid`.
fn user_runtime_path(uid: u32) -> PathBuf {
    PathBuf::from(format!("/run/user/{uid}"))
}

/// `dir`, when it is a directory, not a symlink, and `uid` owns it.
fn owned_directory(dir: PathBuf, uid: u32) -> Option<PathBuf> {
    let found = std::fs::symlink_metadata(&dir).ok()?;
    (found.is_dir() && found.uid() == uid).then_some(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(vars: &[(&str, &str)]) -> Env {
        env_with_user_dir(vars, None)
    }

    fn env_with_user_dir(vars: &[(&str, &str)], user_dir: Option<&str>) -> Env {
        Env::from_vars_and_user_dir(
            |name| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| OsString::from(value))
            },
            user_dir.map(PathBuf::from),
        )
    }

    #[test]
    fn systemds_user_directory_counts_only_as_this_users_own_directory() {
        let temp = tempfile::tempdir().unwrap();
        let uid = rustix::process::geteuid().as_raw();
        let dir = temp.path().join("1000");
        assert_eq!(owned_directory(dir.clone(), uid), None);
        std::fs::create_dir(&dir).unwrap();
        assert_eq!(owned_directory(dir.clone(), uid), Some(dir.clone()));
        assert_eq!(owned_directory(dir.clone(), uid.wrapping_add(1)), None);
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert_eq!(owned_directory(link, uid), None);
        let file = temp.path().join("file");
        std::fs::write(&file, "").unwrap();
        assert_eq!(owned_directory(file, uid), None);
    }

    #[test]
    fn without_xdg_runtime_dir_systemds_user_directory_comes_before_the_home() {
        let user_dir = Some("/run/user/1000");
        let home = ("HOME", "/home/me");
        let unset = env_with_user_dir(&[home], user_dir);
        assert_eq!(
            unset.runtime_dir.as_deref(),
            Some(Path::new("/run/user/1000"))
        );
        assert_eq!(
            unset.other_runtime_dirs,
            [PathBuf::from("/home/me/.local/run")]
        );
        // Every candidate but the one in use is still checked, each once.
        for (runtime, others) in [
            ("/run/user/1000", vec!["/home/me/.local/run"]),
            ("/home/me/.local/run", vec!["/run/user/1000"]),
            ("/tmp/run", vec!["/run/user/1000", "/home/me/.local/run"]),
        ] {
            let set = env_with_user_dir(&[("XDG_RUNTIME_DIR", runtime), home], user_dir);
            assert_eq!(set.runtime_dir.as_deref(), Some(Path::new(runtime)));
            assert_eq!(
                set.other_runtime_dirs,
                others.into_iter().map(PathBuf::from).collect::<Vec<_>>()
            );
        }
        assert_eq!(env(&[home]).other_runtime_dirs, Vec::<PathBuf>::new());
    }

    #[test]
    fn a_test_build_takes_the_user_directory_from_its_sandbox_only() {
        assert_eq!(TEST_ROOT_ENV, muster_testkit::sandbox::ROOT_ENV);
        let temp = tempfile::tempdir().unwrap();
        let sandbox = muster_testkit::sandbox::Sandbox::new(temp.path());
        let vars = |name: &str| (name == TEST_ROOT_ENV).then(|| temp.path().as_os_str().to_owned());
        // No stand-in yet: no user directory at all, not the real one.
        assert_eq!(Env::from_vars(vars).runtime_dir, None);
        assert_eq!(Env::from_vars(|_| None).runtime_dir, None);
        std::fs::create_dir(sandbox.user_runtime_dir()).unwrap();
        assert_eq!(
            Env::from_vars(vars).runtime_dir,
            Some(sandbox.user_runtime_dir())
        );
    }

    #[test]
    fn a_test_build_refuses_directories_outside_its_sandbox() {
        let real = Path::new("/run/user/1000");
        let root = Some(Path::new("/tmp/t"));
        let inside = [("XDG_RUNTIME_DIR", "/tmp/t/run"), ("HOME", "/tmp/t/home")];
        let stand_in = env_with_user_dir(&inside, Some("/tmp/t/user-run"));
        assert_eq!(stand_in.sandboxed(root, real), Ok(()));
        for outside in [
            env_with_user_dir(&inside, Some("/run/user/1000")),
            env(&[("XDG_RUNTIME_DIR", "/run/user/1000")]),
            env(&[("XDG_RUNTIME_DIR", "/tmp/t/run"), ("HOME", "/home/me")]),
            env(&[("XDG_RUNTIME_DIR", "/tmp/t/../run")]),
            env(&[("XDG_RUNTIME_DIR", "/tmp/together")]),
        ] {
            let reason = outside.sandboxed(root, real).unwrap_err();
            assert!(reason.contains("is outside /tmp/t"), "{reason}");
        }
        // No sandbox, or one wide enough to hold the real directory.
        for root in [None, Some("relative"), Some("/"), Some("/run/user")] {
            let reason = stand_in.sandboxed(root.map(Path::new), real).unwrap_err();
            assert!(reason.starts_with(TEST_ROOT_ENV), "{reason}");
        }
    }

    #[test]
    fn the_variables_are_read() {
        let env = env(&[
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("HOME", "/home/me"),
            ("MUSTER_SURREAL_BIN", "/opt/surreal"),
        ]);
        assert_eq!(
            env.runtime_dir.as_deref(),
            Some(Path::new("/run/user/1000"))
        );
        assert_eq!(env.home.as_deref(), Some(Path::new("/home/me")));
        assert_eq!(env.surreal_bin.as_deref(), Some(Path::new("/opt/surreal")));
        assert_eq!(env.root_password_file, Path::new("/etc/muster/root.pass"));
    }

    #[test]
    fn absent_or_relative_runtime_directory_falls_back_to_the_home() {
        for runtime in ["", "relative/run"] {
            let env = env(&[("XDG_RUNTIME_DIR", runtime), ("HOME", "/home/me")]);
            assert_eq!(
                env.runtime_dir.as_deref(),
                Some(Path::new("/home/me/.local/run"))
            );
        }
        assert_eq!(
            env(&[("HOME", "/home/me")]).runtime_dir.as_deref(),
            Some(Path::new("/home/me/.local/run"))
        );
    }

    #[test]
    fn unset_empty_and_relative_values_are_none() {
        let unset = env(&[]);
        assert_eq!(
            (unset.runtime_dir, unset.home, unset.surreal_bin),
            (None, None, None)
        );
        let empty = env(&[
            ("XDG_RUNTIME_DIR", ""),
            ("HOME", ""),
            ("MUSTER_SURREAL_BIN", ""),
        ]);
        assert_eq!(
            (empty.runtime_dir, empty.home, empty.surreal_bin),
            (None, None, None)
        );
        assert_eq!(env(&[("XDG_RUNTIME_DIR", "run/user")]).runtime_dir, None);
    }
}
