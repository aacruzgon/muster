//! What an admin command takes from its surroundings, in one value, so tests give their own
//! instead of changing the process's environment.

use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

/// The environment variable naming the `surreal` binary the commands run, instead of the
/// pinned one under `/opt/muster` or the one on `PATH`.
pub(crate) const SURREAL_BIN_ENV: &str = "MUSTER_SURREAL_BIN";

/// Where the root password is: written at install, mode 600 and owned by root
/// (docs/operations.md, "Install and update").
pub(crate) const ROOT_PASSWORD_FILE: &str = "/etc/muster/root.pass";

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
    pub(crate) fn from_process() -> Self {
        Self::from_vars(|name| std::env::var_os(name))
    }

    /// The surroundings that `var` describes. An empty variable counts as unset, and so
    /// does a relative `XDG_RUNTIME_DIR`, which the XDG base directory specification says
    /// to ignore.
    pub(crate) fn from_vars(var: impl Fn(&str) -> Option<OsString>) -> Self {
        Self::from_vars_and_user_dir(var, user_runtime_dir())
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
}

/// systemd's runtime directory for this user, `/run/user/<uid>`, on Linux when it is a
/// directory this user owns: where a `musterd` under systemd keeps its admin socket.
fn user_runtime_dir() -> Option<PathBuf> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let uid = rustix::process::geteuid().as_raw();
    owned_directory(PathBuf::from(format!("/run/user/{uid}")), uid)
}

/// `dir`, when it is a directory, not a symlink, and `uid` owns it.
fn owned_directory(dir: PathBuf, uid: u32) -> Option<PathBuf> {
    let found = std::fs::symlink_metadata(&dir).ok()?;
    (found.is_dir() && found.uid() == uid).then_some(dir)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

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
