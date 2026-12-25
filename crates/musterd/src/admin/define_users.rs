//! `musterd admin define-users`, as root: the namespace and the `STRICT` database if they
//! don't exist, then the three database users from their password files, at setup and after
//! every restore, whose export holds no users (docs/security.md, "SurrealDB credentials";
//! docs/backup-and-recovery.md, "Restore", step 5).
//!
//! Each user is defined with `OVERWRITE`, so running it again sets every password and
//! duration to what the files and this binary say. The namespace and database are defined
//! only if they don't exist, so a restored database stays as it was.
//!
//! The first time it defines `muster_admin` in a database, it writes when in the user's
//! comment, and keeps that when it runs again. An export holds no users, so the comment tells
//! a database that was restored since from the one before the restore, which is how `migrate`
//! knows which export to go back to ([`first_defined`]).
//!
//! The root password is `/etc/muster/root.pass`, which only root can read, so the command
//! runs under `sudo`, with `--config` naming your `musterd.toml`: the users' password files
//! are read from its directory. A single-user install keeps it in its own mode-700
//! configuration directory instead and names it with `--root-password-file`, with no `sudo`
//! (deploy/install-local-mac.sh).

use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;

use jiff::Timestamp;
use serde_json::Value;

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

/// The database's users as they are: its last statement's result is [`first_defined`]'s
/// argument.
pub(crate) const READ_USERS: &str = "RETURN (INFO FOR DB STRUCTURE).users";

/// What `muster_admin`'s comment says before the time `define-users` first defined it.
const FIRST_DEFINED: &str = "first defined ";

/// When `define-users` first defined `muster_admin` in the database whose users are `users`
/// ([`READ_USERS`]), as `20261225T091500.123Z`. `None` if there is no such user, or a
/// `musterd` from before this was written defined it.
pub(crate) fn first_defined(users: &Value) -> Option<&str> {
    admin_in(users)?
        .get("comment")?
        .as_str()?
        .strip_prefix(FIRST_DEFINED)
        // It becomes part of a file's name.
        .filter(|at| {
            !at.is_empty()
                && at
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b"TZ.".contains(&b))
        })
}

/// `muster_admin` among `users`.
fn admin_in(users: &Value) -> Option<&Value> {
    users
        .as_array()?
        .iter()
        .find(|user| user["name"] == MUSTER_ADMIN.name)
}

/// The namespace and the database, sent as one request, and the users the database has.
fn database_statements() -> String {
    format!(
        "DEFINE NAMESPACE IF NOT EXISTS {NAMESPACE}; USE NS {NAMESPACE}; \
         DEFINE DATABASE IF NOT EXISTS {DATABASE} STRICT; USE DB {DATABASE}; {READ_USERS};"
    )
}

/// The users, sent as one request, with `first_defined` in `muster_admin`'s comment.
fn user_statements(users: &[(DatabaseUser, Secret)], first_defined: Option<&str>) -> String {
    let mut query = format!("USE NS {NAMESPACE}; USE DB {DATABASE};");
    for (user, password) in users {
        // Writing into a `String` doesn't fail.
        write!(
            query,
            " DEFINE USER OVERWRITE {name} ON DATABASE PASSWORD {password} ROLES {role} \
             {TOKEN_DURATIONS}",
            name = user.name,
            password = literal(password.expose()),
            role = user.role,
        )
        .ok();
        if let Some(at) = first_defined
            && *user == MUSTER_ADMIN
        {
            write!(
                query,
                " COMMENT {}",
                literal(&format!("{FIRST_DEFINED}{at}"))
            )
            .ok();
        }
        query.push(';');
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
    let found = sql.query(&database_statements()).await?;
    let found = found.last().ok_or(SqlError::Unexpected)?;
    // A user from before the comment keeps none: a new one would say the database was restored.
    let at = match admin_in(found) {
        Some(_) => first_defined(found).map(str::to_owned),
        None => Some(Timestamp::now().strftime("%Y%m%dT%H%M%S%.3fZ").to_string()),
    };
    sql.query(&user_statements(&users, at.as_deref()))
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
        assert!(database_statements().starts_with(
            "DEFINE NAMESPACE IF NOT EXISTS muster; USE NS muster; \
             DEFINE DATABASE IF NOT EXISTS main STRICT; USE DB main;"
        ));
        let query = user_statements(&users, None);
        assert!(query.starts_with("USE NS muster; USE DB main; DEFINE USER"));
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

    #[test]
    fn only_a_time_define_users_wrote_is_read_back() {
        let users = |comment: serde_json::Value| {
            serde_json::json!([
                {"name": "musterd", "comment": "first defined 20250101T000000.000Z"},
                {"name": "muster_admin", "comment": comment},
            ])
        };
        let at = "20261225T091500.123Z";
        let written = users(format!("{FIRST_DEFINED}{at}").into());
        assert_eq!(first_defined(&written), Some(at));
        for other in ["", "ours", "first defined ", "first defined ../../x"] {
            assert_eq!(first_defined(&users(other.into())), None, "{other}");
        }
        assert_eq!(first_defined(&users(serde_json::Value::Null)), None);
        assert_eq!(first_defined(&serde_json::json!([])), None);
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
