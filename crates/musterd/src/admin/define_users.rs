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
//! are read from its directory. A single-user install keeps it in its own mode-700
//! configuration directory instead and names it with `--root-password-file`, with no `sudo`
//! (deploy/install-local-mac.sh).

use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;

use crate::admin::error::AdminError;
use crate::admin::sql::{Sql, SqlError};
use crate::admin::{DATABASE, NAMESPACE, ROOT_USER, Setup, write_line};
use crate::{Secret, read_password};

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

/// Runs `define-users`, signing in as root with the password in `root_password_file`.
pub(crate) async fn run(
    setup: &Setup,
    root_password_file: &Path,
    out: &mut impl Write,
) -> Result<(), AdminError> {
    // Every file is read before anything is defined, so a missing one changes nothing.
    let root = read_password(root_password_file)?;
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

    #[test]
    fn a_password_is_never_printed() {
        let secret = Secret::new("hunter2");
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
            .map(|user| (user, Secret::new("p")))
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
