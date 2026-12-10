//! What an admin command takes from its surroundings, in one value, so tests give their own
//! instead of changing the process's environment.

use std::ffi::OsString;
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
    /// Where the admin socket lives: absolute `$XDG_RUNTIME_DIR`, else `~/.local/run`.
    pub(crate) runtime_dir: Option<PathBuf>,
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
        let path = |name: &str| {
            var(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let home = path("HOME");
        let runtime_dir = path("XDG_RUNTIME_DIR")
            .filter(|dir| dir.is_absolute())
            .or_else(|| {
                home.as_deref()
                    .filter(|dir| dir.is_absolute())
                    .map(|dir| dir.join(".local/run"))
            });
        Self {
            runtime_dir,
            home,
            surreal_bin: path(SURREAL_BIN_ENV),
            root_password_file: PathBuf::from(ROOT_PASSWORD_FILE),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn env(vars: &[(&str, &str)]) -> Env {
        Env::from_vars(|name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(value))
        })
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
