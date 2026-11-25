//! `musterd admin define-users`, as root: the namespace and the `STRICT` database if they
//! don't exist, then the three database users from their password files, at setup and after
//! every restore, whose export holds no users (docs/security.md, "SurrealDB credentials";
//! docs/backup-and-recovery.md, "Restore", step 5).
//!
//! Each user is defined with `OVERWRITE`, so running it again sets every password and
//! duration to what the files and this binary say. The namespace and database are defined
//! only if they don't exist, so a restored database stays as it was.
//!
//! The root password is `/etc/muster/root.pass`, which only root can read, so the command
//! runs under `sudo`, with `--config` naming your `musterd.toml`: the users' password files
//! are read from its directory.

use std::fmt::{self, Write as _};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::admin::env::Env;
use crate::admin::error::AdminError;
use crate::admin::sql::{Sql, SqlError};
use crate::admin::{DATABASE, NAMESPACE, ROOT_USER, Setup, write_line};

/// The lifetimes written on every user: the ones `muster-store`'s session policy assumes
/// (docs/security.md; review N20).
pub(crate) const TOKEN_DURATIONS: &str = "DURATION FOR TOKEN 1h, FOR SESSION NONE";

/// One of Muster's database users.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DatabaseUser {
    /// Its name.
    pub(crate) name: &'static str,
    /// Its role on the database.
    pub(crate) role: &'static str,
    /// The file beside `musterd.toml` that holds its password.
    pub(crate) password_file: &'static str,
}

/// `musterd`, the server's own user.
pub(crate) const MUSTERD: DatabaseUser = DatabaseUser {
    name: "musterd",
    role: "EDITOR",
    password_file: "musterd.pass",
};
/// `muster_admin`, for migrations, `verify` and `expire-all --direct`.
pub(crate) const MUSTER_ADMIN: DatabaseUser = DatabaseUser {
    name: "muster_admin",
    role: "OWNER",
    password_file: "admin.pass",
};
/// `muster_backup`, for `surreal export`.
pub(crate) const MUSTER_BACKUP: DatabaseUser = DatabaseUser {
    name: "muster_backup",
    role: "VIEWER",
    password_file: "backup.pass",
};
/// The three users `define-users` defines.
pub(crate) const USERS: [DatabaseUser; 3] = [MUSTERD, MUSTER_ADMIN, MUSTER_BACKUP];

/// A password read from its file. `Debug` never prints it.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Secret(String);

impl Secret {
    /// The password, for the one place that sends it.
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// Why a password file can't be used.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub(crate) enum PasswordFileError {
    /// The file couldn't be read.
    #[error("can't read the password file {}", .path.display())]
    Read {
        /// The file.
        path: PathBuf,
        /// What the operating system said.
        #[source]
        source: io::Error,
    },
    /// The file holds no password.
    #[error("the password file {} is empty", .0.display())]
    Empty(PathBuf),
    /// The password holds a control character, such as a second line.
    #[error("the password in {} holds a control character or a second line", .0.display())]
    ControlCharacter(PathBuf),
}

/// The password in `path`: the file's text without one newline at its end, `\n` or `\r\n`,
/// as `musterd` reads its own copy of `musterd.pass`, so the user is defined with the
/// password `musterd` signs in with. Any other control character, a second newline
/// included, is refused.
pub(crate) fn read_password(path: &Path) -> Result<Secret, PasswordFileError> {
    let text = std::fs::read_to_string(path).map_err(|source| PasswordFileError::Read {
        path: path.to_owned(),
        source,
    })?;
    let password = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(&text);
    if password.is_empty() {
        return Err(PasswordFileError::Empty(path.to_owned()));
    }
    if password.chars().any(char::is_control) {
        return Err(PasswordFileError::ControlCharacter(path.to_owned()));
    }
    Ok(Secret(password.to_owned()))
}

/// `text` as a SurrealQL string literal. `text` has no control characters.
fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// The statements, sent as one request.
fn statements(users: &[(DatabaseUser, Secret)]) -> String {
    let mut query = format!(
        "DEFINE NAMESPACE IF NOT EXISTS {NAMESPACE}; USE NS {NAMESPACE}; \
         DEFINE DATABASE IF NOT EXISTS {DATABASE} STRICT; USE DB {DATABASE};"
    );
    for (user, password) in users {
        // Writing into a `String` doesn't fail.
        write!(
            query,
            " DEFINE USER OVERWRITE {name} ON DATABASE PASSWORD {password} ROLES {role} \
             {TOKEN_DURATIONS};",
            name = user.name,
            password = literal(password.expose()),
            role = user.role,
        )
        .ok();
    }
    query
}

/// `error` with every password removed from what the server said, should it quote one.
fn without_passwords(error: SqlError, users: &[(DatabaseUser, Secret)]) -> SqlError {
    match error {
        SqlError::Statement { index, mut message } => {
            for (_, password) in users {
                for text in [literal(password.expose()), password.expose().to_owned()] {
                    message = message.replace(&text, "<redacted>");
                }
            }
            SqlError::Statement { index, message }
        }
        other => other,
    }
}

/// Runs `define-users`.
pub(crate) async fn run(setup: &Setup, env: &Env, out: &mut impl Write) -> Result<(), AdminError> {
    // Every file is read before anything is defined, so a missing one changes nothing.
    let root = read_password(&env.root_password_file)?;
    let users = USERS
        .into_iter()
        .map(|user| {
            read_password(&setup.directory.join(user.password_file))
                .map(|password| (user, password))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let endpoint = setup.endpoint()?;
    let sql = Sql::root(&endpoint, ROOT_USER, root.expose()).await?;
    sql.query(&statements(&users))
        .await
        .map_err(|error| without_passwords(error, &users))?;
    write_line(
        out,
        format_args!(
            "namespace {NAMESPACE} and database {DATABASE} are defined; the users musterd, \
             muster_admin and muster_backup have the passwords in {}",
            setup.directory.display()
        ),
    )
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use proptest::test_runner::{Config, RngSeed};

    use super::*;

    fn write(text: &str) -> Result<Secret, PasswordFileError> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.pass");
        std::fs::write(&path, text).unwrap();
        read_password(&path)
    }

    #[test]
    fn a_password_is_its_files_text_without_one_newline_at_the_end() {
        for text in ["s3cret", "s3cret\n", "s3cret\r\n"] {
            assert_eq!(write(text).unwrap().expose(), "s3cret", "{text:?}");
        }
        assert_eq!(write(" a b \n").unwrap().expose(), " a b ");
    }

    #[test]
    fn an_empty_or_two_line_file_and_a_missing_one_are_refused() {
        for text in ["", "\n", "\r\n"] {
            assert!(
                matches!(write(text), Err(PasswordFileError::Empty(_))),
                "{text:?}"
            );
        }
        for text in [
            "one\ntwo",
            "tab\there",
            "nul\0",
            "s3cret\n\n",
            "s3cret\r\n\n",
            "s3cret\r",
        ] {
            assert!(
                matches!(write(text), Err(PasswordFileError::ControlCharacter(_))),
                "{text:?}"
            );
        }
        let err = read_password(Path::new("/nonexistent/x.pass")).unwrap_err();
        assert!(matches!(err, PasswordFileError::Read { .. }), "{err}");
    }

    #[test]
    fn a_password_is_never_printed() {
        let secret = Secret("hunter2".to_owned());
        assert!(!format!("{secret:?}").contains("hunter2"));
        let users = [(MUSTERD, secret)];
        let error = SqlError::Statement {
            index: 4,
            message: "bad: 'hunter2' and hunter2".to_owned(),
        };
        let shown = without_passwords(error, &users).to_string();
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains("<redacted>"), "{shown}");
    }

    #[test]
    fn every_user_is_defined_with_its_role_and_the_store_s_durations() {
        let users: Vec<_> = USERS
            .into_iter()
            .map(|user| (user, Secret("p".to_owned())))
            .collect();
        let query = statements(&users);
        assert!(query.starts_with(
            "DEFINE NAMESPACE IF NOT EXISTS muster; USE NS muster; \
             DEFINE DATABASE IF NOT EXISTS main STRICT; USE DB main;"
        ));
        for (name, role) in [
            ("musterd", "EDITOR"),
            ("muster_admin", "OWNER"),
            ("muster_backup", "VIEWER"),
        ] {
            let statement = format!(
                "DEFINE USER OVERWRITE {name} ON DATABASE PASSWORD 'p' ROLES {role} \
                 DURATION FOR TOKEN 1h, FOR SESSION NONE;"
            );
            assert!(query.contains(&statement), "{query}");
        }
        assert_eq!(TOKEN_DURATIONS, muster_testkit::surreal::USER_DURATIONS);
        // The store replaces its session by this lifetime.
        assert_eq!(
            muster_store::SessionPolicy::default().token_lifetime,
            std::time::Duration::from_hours(1)
        );
    }

    /// What a SurrealQL parser reads back from a literal [`literal`] wrote.
    fn unquote(literal: &str) -> Option<String> {
        let body = literal.strip_prefix('\'')?.strip_suffix('\'')?;
        let mut out = String::new();
        let mut chars = body.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => out.push(chars.next()?),
                '\'' => return None,
                c => out.push(c),
            }
        }
        Some(out)
    }

    proptest! {
        #![proptest_config(Config {
            rng_seed: RngSeed::Fixed(0xD5_0002),
            ..Config::default()
        })]

        /// A literal holds its text and nothing ends it early. The server test reads
        /// literals of the same kind back from SurrealDB itself.
        #[test]
        fn a_literal_holds_exactly_its_text(text in "\\PC*") {
            prop_assert_eq!(unquote(&literal(&text)), Some(text));
        }
    }
}
