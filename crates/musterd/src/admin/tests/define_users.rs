//! `define-users` against a server with nothing on it (docs/security.md, "SurrealDB
//! credentials").

use muster_core::ExitCode;
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, Provision, ScratchServer};
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{Config, RngSeed, TestRunner};

use super::{Rig, chain, rows, server};
use crate::admin::Admin;
use crate::admin::define_users::{READ_USERS, USERS, first_defined};
use crate::admin::error::AdminError;
use crate::admin::sql::SqlError;

/// `define-users` with root's password at the default path, which the rig points at its own
/// directory.
pub(super) const DEFINE_USERS: Admin = Admin::DefineUsers {
    root_password_file: None,
};

fn login(name: &str, password: &str) -> Login {
    Login {
        username: name.to_owned(),
        password: password.to_owned(),
    }
}

async fn signs_in(server: &ScratchServer, name: &str, password: &str) -> bool {
    server
        .signin_database(NAMESPACE, DATABASE, &login(name, password))
        .await
        .is_ok()
}

/// A bare server and a rig with a password for each user.
pub(super) async fn bare(passwords: [&str; 3]) -> Option<(ScratchServer, Rig)> {
    let server = server(Provision::Bare).await?;
    let rig = Rig::of(&server);
    for (user, password) in USERS.into_iter().zip(passwords) {
        rig.password(user.password_file, password);
    }
    Some((server, rig))
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_server_gets_the_strict_database_and_the_three_users_once_or_twice() {
    let passwords = ["musterd-pw", "admin-pw", "backup-pw"];
    let Some((server, rig)) = bare(passwords).await else {
        return;
    };
    // Nothing signs in before.
    assert!(!signs_in(&server, "musterd", passwords[0]).await);

    let out = rig.run(DEFINE_USERS).await.ok();
    assert!(out.contains("database main"), "{out}");
    for password in passwords {
        assert!(!out.contains(password), "{out}");
    }
    let namespace = rows(&server, "INFO FOR NS").await;
    let database = namespace["databases"]["main"].as_str().unwrap();
    assert!(database.contains(" STRICT"), "{database}");
    let info = rows(&server, "INFO FOR DB").await;
    let users = info["users"].as_object().unwrap();
    assert_eq!(users.len(), 3, "{users:?}");
    for (name, role) in [
        ("musterd", "EDITOR"),
        ("muster_admin", "OWNER"),
        ("muster_backup", "VIEWER"),
    ] {
        let definition = users[name].as_str().unwrap();
        let tail = format!("ROLES {role} DURATION FOR TOKEN 1h, FOR SESSION NONE");
        assert!(definition.contains(&tail), "{definition}");
    }
    let defined = rows(&server, READ_USERS).await;
    let defined = first_defined(&defined).expect("the time it first defined them");
    for (user, password) in USERS.into_iter().zip(passwords) {
        assert!(
            signs_in(&server, user.name, password).await,
            "{}",
            user.name
        );
    }
    // A user signs in only with its own password.
    assert!(!signs_in(&server, "musterd", passwords[1]).await);

    // Twice more: the same definitions, and the data the database holds is left alone.
    rows(&server, "DEFINE TABLE kept; CREATE kept:one").await;
    rig.run(DEFINE_USERS).await.ok();
    rig.run(DEFINE_USERS).await.ok();
    assert_eq!(rows(&server, "INFO FOR NS").await, namespace);
    let kept = rows(&server, READ_USERS).await;
    assert_eq!(first_defined(&kept), Some(defined), "still the first time");
    let again = rows(&server, "INFO FOR DB").await;
    assert_eq!(
        again["users"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        users.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        rows(&server, "SELECT VALUE id FROM kept").await,
        serde_json::json!(["kept:one"])
    );
    for (user, password) in USERS.into_iter().zip(passwords) {
        assert!(
            signs_in(&server, user.name, password).await,
            "{}",
            user.name
        );
    }

    // The files are the source: a new password takes over, and the old one stops.
    rig.password("musterd.pass", "rotated");
    rig.run(DEFINE_USERS).await.ok();
    assert!(signs_in(&server, "musterd", "rotated").await);
    assert!(!signs_in(&server, "musterd", passwords[0]).await);
}

/// Users an older `musterd` defined say nothing of when, and a time written now would say the
/// database was restored since its last export.
#[tokio::test(flavor = "multi_thread")]
async fn users_that_say_no_first_time_are_given_none() {
    let Some((server, rig)) = bare(["a", "b", "c"]).await else {
        return;
    };
    server
        .sql(
            "DEFINE NAMESPACE muster; USE NS muster; DEFINE DATABASE main STRICT; USE DB main; \
             DEFINE USER muster_admin ON DATABASE PASSWORD 'old' ROLES OWNER",
        )
        .await
        .unwrap();
    rig.run(DEFINE_USERS).await.ok();
    assert_eq!(first_defined(&rows(&server, READ_USERS).await), None);
    assert!(signs_in(&server, "muster_admin", "b").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_that_exists_keeps_its_definition() {
    let Some((server, rig)) = bare(["a", "b", "c"]).await else {
        return;
    };
    // As a restore leaves it: the import defined the database, with a comment of its own
    // here to show it isn't defined again.
    server
        .sql(
            "DEFINE NAMESPACE muster; USE NS muster; \
             DEFINE DATABASE main STRICT COMMENT 'restored'",
        )
        .await
        .unwrap();
    rig.run(DEFINE_USERS).await.ok();
    let namespace = rows(&server, "INFO FOR NS").await;
    let database = namespace["databases"]["main"].as_str().unwrap();
    assert!(database.contains("'restored'"), "{database}");
    assert!(signs_in(&server, "muster_admin", "b").await);
}

/// Passwords full of what could end a SurrealQL string or change its meaning, and random
/// ones: each user signs in with exactly its file's text, so the literal held it whole.
#[tokio::test(flavor = "multi_thread")]
async fn any_password_reaches_surrealdb_unchanged() {
    let mut passwords: Vec<String> = [
        "it's",
        "back\\slash",
        "\\'; REMOVE DATABASE main; --",
        "ends in a backslash \\",
        "\"double\" and `back` quotes",
        "$value ${x} \\u{41} \\n",
        " spaces around ",
        "é 漢 🎉 ⟨⟩",
        "{ } [ ] ( ) # // /* */",
    ]
    .map(str::to_owned)
    .to_vec();
    let mut runner = TestRunner::new(Config {
        rng_seed: RngSeed::Fixed(0xD5_0003),
        ..Config::default()
    });
    let strategy = "[\\PC]{1,24}".prop_filter("a password", |p| !p.chars().any(char::is_control));
    while passwords.len() < 30 {
        passwords.push(strategy.new_tree(&mut runner).unwrap().current());
    }
    let Some((server, rig)) = bare(["a", "b", "c"]).await else {
        return;
    };
    let (threes, rest) = passwords.as_chunks::<3>();
    assert_eq!(rest, [""; 0]);
    for three in threes {
        for (user, password) in USERS.into_iter().zip(three) {
            rig.password(user.password_file, password);
        }
        rig.run(DEFINE_USERS).await.ok();
        for (user, password) in USERS.into_iter().zip(three) {
            assert!(signs_in(&server, user.name, password).await, "{password:?}");
        }
    }
    // None of them ran as a statement.
    assert!(rows(&server, "INFO FOR NS").await["databases"]["main"].is_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_password_file_changes_nothing() {
    let Some((server, rig)) = bare(["a", "b", "c"]).await else {
        return;
    };
    for missing in ["backup.pass", "root.pass"] {
        let path = rig.dir.path().join(missing);
        let held = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let error = rig.run(DEFINE_USERS).await.err();
        assert_eq!(error.exit_code(), ExitCode::BadInput);
        let shown = chain(error);
        assert!(shown.contains(missing), "{shown}");
        crate::tests::write_secret(&path, held);
    }
    assert!(!signs_in(&server, "musterd", "a").await);
    assert!(!signs_in(&server, "muster_admin", "b").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_root_password_is_refused_and_defines_nothing() {
    let Some((server, rig)) = bare(["a", "b", "c"]).await else {
        return;
    };
    rig.password("root.pass", "not-the-root-password");
    let error = rig.run(DEFINE_USERS).await.err();
    assert!(
        matches!(&error, AdminError::Sql(SqlError::SignIn { user, .. }) if user == "root"),
        "{error}"
    );
    assert_eq!(error.exit_code(), ExitCode::Unreachable);
    assert!(!chain(error).contains("not-the-root-password"));
    assert!(!signs_in(&server, "musterd", "a").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn root_password_file_reads_root_s_password_from_the_named_file_and_no_other() {
    let Some((server, rig)) = bare(["a", "b", "c"]).await else {
        return;
    };
    // The single-user install's place: under the home, named with `~/`, and no file at
    // the default path, so a run that read it would fail.
    let default = rig.dir.path().join("root.pass");
    let held = std::fs::read(&default).unwrap();
    std::fs::remove_file(&default).unwrap();
    let own = rig.dir.path().join("home/config");
    std::fs::create_dir_all(&own).unwrap();
    crate::tests::write_secret(&own.join("root.pass"), held);

    let out = rig
        .run(Admin::DefineUsers {
            root_password_file: Some("~/config/root.pass".into()),
        })
        .await
        .ok();
    assert!(out.contains("database main"), "{out}");
    assert!(signs_in(&server, "musterd", "a").await);
    assert!(signs_in(&server, "muster_backup", "c").await);
}
